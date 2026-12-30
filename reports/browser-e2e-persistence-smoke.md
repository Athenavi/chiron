# 真实浏览器 E2E：只读工具与刷新/重启后的已落库恢复（Chrome 153 / Edge 159）

- 日期：2026-12-30（Asia/Shanghai）；浏览器正式运行时段 UTC `2026-12-30T00:45:20.507Z–00:46:00.503Z`（Chrome）与 `2026-12-30T00:46:25.668Z–00:47:07.773Z`（Edge）。
- 基线：分支 `gpui-kit`，HEAD `1542787`（`fix(gateway): harden login and patch web input diff`）。开始时 `git status --short --branch` 只有分支行，工作区干净。
- 本任务允许范围：`rust/crates/chiron-ui/**`、`rust/crates/chiron-web/**`、`rust/crates/chiron-client/**`、`rust/crates/chiron-cli/**`，以及新增 `reports/browser-e2e-persistence-*`。**本轮没有修改任何产品源码**；只在 `reports/` 新增证据文件。未改动 gateway/engine/store/vendor/docs/Cargo.toml；未 commit/checkout/stash。
- 并发说明：验证期间另一个 agent 在改 `rust/crates/chiron-gateway`（`Cargo.toml`、`src/auth.rs`、`src/sqlite.rs`、`tests/sqlite.rs`）并连带修改了 `rust/Cargo.lock`；这些不在本任务范围，未被本任务触碰或回退。`cargo build -p chiron-cli` 与 `cargo test -p chiron-cli` 均一次成功，未遇到 gateway 中间态编译错误。
- **结论：通过。** 最新 release wasm（与上一轮同一份：25,301,203 B / SHA-256 `0cd9881f…`）+ 真实 `chiron-cli serve --web-dir ... --workspace ...` + 仅回环的本地 OpenAI-compatible SSE stub 下，Chrome 153 与 Edge 159 都完整走通：
  1. 一个 assistant 消息内的 `list_files` + `read_file` 两个只读工具调用（`READ_CASE`）：两个工具卡都出现且有结果、无审批按钮、没有 `POST /approvals`；随后读取工具结果并返回最终文本。
  2. 同一会话 `Ctrl/Cmd` 刷新等价操作（CDP `Page.reload`）后：重新 bootstrap 并 `GET /v1/sessions`、`GET /v1/sessions/{id}/messages`，同一会话的 5 条消息（user、assistant-tool-call、tool、tool、assistant）全部恢复；**Token 用量按当前设计被清空（刷新后 UI 不显示）**。
  3. 停止 CLI、用同一 `--data-dir`/`--workspace` 重启后，从新 origin 重新打开页面：同一会话与同样 5 条消息仍在；随后发送一条新消息完成第二个文本回合（55 输入 / 22 输出），证明重启后可用。
  4. 两浏览器各自的 **57/57** 项自动化检查通过（`overallPassed=true`），0 个 HTTP 4xx/5xx、0 个 `console.error`、0 个未捕获异常/未处理 rejection；数据库只读核对、工作区与 stub 上游记录相互一致。

| 浏览器 | 版本 | 视口 / DPR | 只读工具（同一条 assistant 消息 2 个调用） | 刷新恢复 | 重启恢复 | 重启后第二回合 | 浏览器请求 | console.error / 异常 / 未处理 rejection | 自动化检查 |
| --- | --- | --- | --- | --- | --- | --- | ---: | --- | --- |
| Chrome | 153.0.8010.53 | 1418×802 / 1 | 通过，2 卡，0 审批 | 通过，5 条 | 通过，5 条 | 通过，55/22 | 26（23×200 + 3×201） | 0 / 0 / 0 | 57/57 |
| Edge | 159.0.4402.78 | 1418×802 / 1 | 通过，2 卡，0 审批 | 通过，5 条 | 通过，5 条 | 通过，55/22 | 26（23×200 + 3×201） | 0 / 0 / 0 | 57/57 |

> 说明：`list_files` 与 `read_file` 虽在**同一条 assistant 消息**的两个 `tool_calls` 中，但当前 engine 运行时按 `for call in &calls` 顺序执行并逐条发出 `tool_result`（`rust/crates/chiron-engine/src/runtime.rs` 的工具循环）；本报告覆盖的是「同一 assistant 消息中的多个只读工具调用」，**不是平行执行**。

## 1. 源码完整性

- 开始时 HEAD `1542787`、工作区干净。以下为构建前（08:37Z 前）与全部浏览器验证、cargo 测试/clippy 之后（报告写入前）的目录聚合 SHA-256；口径：每个目录排除 `dist/`、`target/`，按相对路径排序，对 `"<文件 SHA-256>  <相对路径>"` 行以 LF 连接后取 SHA-256。**四个允许范围全部一致，说明 release wasm 对应本轮验证的源码且本轮未改源码。**

| 范围 | 文件数 | SHA-256（构建前 = 最终） |
| --- | ---: | --- |
| `rust/crates/chiron-ui` | 7 | `d60ca2f5d26f89506741d6d9386d7fd3132031147436ca8060934e0398ac7c8f` |
| `rust/crates/chiron-web`（排除 dist） | 8 | `f10389c15292c4754c485d18719b4d756bae4d0a70b3b875c9bf8509a4688094` |
| `rust/crates/chiron-client` | 17 | `1f71eb5193f89646ba85406d44538ac11926036c4e1cbb3bb2df7183984355b3` |
| `rust/crates/chiron-cli` | 12 | `95fa58041d6172ca6cbe3e0aced45c530411d3bd3685aa4996b0889341c64621` |
| `rust/crates/chiron-web/scripts/build-wasm.ps1` | 1 | `dddcb3f2afeaf63278ceac9cc7aa76c1fcb91918029b24d4c850f8ec69ed1c0b` |

- `rust/Cargo.lock` 在两个时点的哈希不同（`b4b7968e…` → `dd6b3743…`），来自并发修改 gateway 的另一个 agent，非本任务所为；本任务没有改锁文件。最终 `git status` 中的已跟踪修改只有该 agent 的 gateway 文件与 `Cargo.lock`；本任务唯一在库新增为 `reports/browser-e2e-persistence-*`（未跟踪）。`rust/crates/chiron-web/dist/` 保持被 `.gitignore:201` 忽略。

## 2. Release wasm 构建与真实 CLI

### 2.1 `chiron-web` release dist

```powershell
# 仓库根 D:\desket\compare\chiron
powershell -NoProfile -ExecutionPolicy Bypass -File rust/crates/chiron-web/scripts/build-wasm.ps1 -BuildProfile release
```

- 退出码 **0**；外层墙钟 **4.98s**，cargo 输出 `Finished release profile [optimized] target(s) in 1.33s`，随后 wasm-bindgen 0.2.130 与页面复制完成，日志末尾 `[chiron-web] done, output directory: ...\dist`。
- 这是**带已有依赖/编译缓存的增量 release 构建**；未启用 wasm-opt/LTO/strip。wasm 与 JS 的哈希与上一轮 `reports/browser-e2e-input-fix.md` 的 release 产物逐字节相同（`0cd9881f…` / `88f07e32…`），说明期间 UI/Web 源码未变。

| `dist/` 文件 | 字节 | MiB | SHA-256 |
| --- | ---: | ---: | --- |
| `chiron_web_bg.wasm` | 25,301,203 | 24.1291 | `0cd9881f7c7927d43cf36746215a588c3166993e55b9830863b7af5659892a61` |
| `chiron_web.js` | 176,091 | 0.1679 | `88f07e32ced6aa50c3423970fa1ee7d5969e6f96217c229e255f0386365c436a` |
| `index.html` | 3,988 | 0.0038 | `eb72efda4a15c7eee3d585c1b61d65d7f42b27e843a1cd1690e0994537a757c8` |
| **合计** | **25,481,282** | **24.3007** | |

- cargo 直接产物 `rust/target/wasm32-unknown-unknown/release/chiron_web.wasm`：27,095,742 字节，SHA-256 `6e6cb7ca4557d9476aed74436710ed540d9e2b8223e50fcbc4017119889cbdf3`。

### 2.2 CLI

- `cargo build --manifest-path rust/Cargo.toml -p chiron-cli` 退出码 0，墙钟 **6.26s**（cargo 6.17s）；产物 `rust/target/debug/chiron-cli.exe --version` → `chiron-cli 0.1.0`。浏览器验证使用该 **debug 二进制**（由当时 HEAD 源码构建，包括并发 gateway 修改），不是 release CLI。
- 启动日志均确认：`serving static chiron-web assets on the gateway origin`、`OpenAI-compatible agent enabled with workspace tools ... workspace_tools=true tool_count=3`、`chiron gateway listening local_addr=127.0.0.1:<port> ... agent_enabled=true workspace_tools_enabled=true`。
- 两次 `chiron-cli health --url http://127.0.0.1:<port>` 均退出码 0：Chrome 首启端口 16209、重启端口 36454；Edge 首启端口 16497、重启端口 48867；stub 端口分别为 16207 / 16494。四次的输出均为 `health check passed: http://127.0.0.1:<port>/healthz returned HTTP 200 with {"status":"ok"}`。

## 3. 方法

### 3.1 每次运行的独立临时环境与本地 stub

- 每个浏览器使用独立临时 run 目录（data / workspace / profile / logs / shots），位于 `%TEMP%\chiron-browser-e2e-persistence\runs\<browser>-...`；未触碰真实 appdata。CLI `--data-dir` 指向全新临时 data，`--workspace` 指向预置工作区：`notes/read-target.txt`（95 B，内容含 `CHIRON_READ_TARGET_7f3a9c2e 只读工具预置文件` 与 `第二行：READ_ONLY_FILE_CONTENT_MARKER`）和 `alpha.txt`（26 B）。
- 本地 stub（临时 Python 3.14.4 `ThreadingHTTPServer`，仅绑定 `127.0.0.1:0`，无外网访问；已随临时目录清理）提供 `GET /healthz`、`GET /__state` 与 `POST /v1/chat/completions`；SSE 响应头为 `text/event-stream; charset=utf-8`、`Cache-Control: no-cache, no-transform`、`Connection: close`。stub 只记录 `Authorization` 的**存在/方案/是否与每次运行随机生成的 dummy key 匹配**三个布尔值，不记录 key 或 Authorization 原文；请求体里也记录 `requestBodyContainsApiKey` 布尔值（实测 false）。
- `READ_CASE` 场景（首轮）：一次 SSE 回复中返回**一条 assistant 消息的两个 `tool_calls`**：
  - `call_read_list_1` → `list_files`，arguments `{"path":".","depth":2}`；
  - `call_read_file_1` → `read_file`，arguments `{"path":"notes/read-target.txt"}`。
  - 头部块带 `id/type/function.name`，随后按真实 OpenAI SSE 分片追加 arguments，`finish_reason:"tool_calls"`，usage 120/30，`[DONE]`。
- 第二次请求（messages 末尾已是两个 `role=tool`）时，stub 先等待 3 秒（留出截取工具卡的窗口），再分 3 段返回文本、`finish_reason:"stop"`、usage 180/50、`[DONE]`。最终文本明确写出「只读工具已完成：list_files 与 read_file 均成功，没有审批按钮，也没有审批请求。…READ_CASE_FINAL_OK」。
- `RESTART_CASE` 场景（重启后新消息）：直接返回文本 SSE，usage 55/22，结尾 `RESTART_SECOND_TURN_OK`。
- 上游请求中的 `tools` 实际为 `list_files`、`read_file`、`write_file`（完整 schema 见证据 JSON `stub.requests[*].toolNames` 与 CLI 启动日志；stub 只记录是否提供工具和工具名）。
- `list_files`/`read_file` 在工具注册表中标记为不需审批，`write_file` 才需要审批（`rust/crates/chiron-engine/src/workspace.rs`）；因此本场景没有审批交互。网络中没有一次 `POST /v1/sessions/{id}/approvals/...`，截图中也没有「批准/拒绝/编辑」控件；这同时是「只读工具不出现审批按钮」的验证。

### 3.2 真实 CLI `serve`

命令模板（两浏览器相同，参数为各自临时目录；API key 只经环境变量传入，未写入报告/日志）：

```powershell
$env:CHIRON_OPENAI_API_KEY = '<每次运行随机生成的本地 stub dummy key>'
$env:CHIRON_OPENAI_MODEL = 'chiron-persistence-e2e-model'
$env:CHIRON_OPENAI_BASE_URL = 'http://127.0.0.1:<stub-port>/v1'
rust/target/debug/chiron-cli.exe serve `
  --data-dir <TEMP>\runs\<run>\data `
  --bind 127.0.0.1:0 `
  --web-dir D:\desket\compare\chiron\rust\crates\chiron-web\dist `
  --workspace <TEMP>\runs\<run>\workspace
```

- 启动后解析 stdout 中的 `local_addr=127.0.0.1:<port>`，执行真实 `chiron-cli health --url ...`，再用该 `http://127.0.0.1:<port>/` 作为页面 origin（静态资源与 API 同源，无临时反代）。**每次运行启动两次 CLI**（首启 + 停止后用同一 data-dir/workspace 重启），分别记录 health 与端口。
- 重启时旧 CLI 由驱动终止（`SIGTERM`），新 CLI 在同一 data/workspace 上重新打开 SQLite；两次启动日志均显示 `workspace_tools=true tool_count=3`。

### 3.3 浏览器、原始 CDP 与真实输入

- 浏览器：Chrome **153.0.8010.53**（`C:\Users\athenavi\AppData\Local\Google\Chrome\Application\chrome.exe`）与 Edge **159.0.4402.78**（`C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe`），均 headless、独立临时 `--user-data-dir`、`--remote-debugging-port=0`、`--window-size=1440,900`、禁用扩展/后台网络/翻译/代理；浏览器子进程环境过滤全部 `CHIRON_*`。
- 驱动：本轮临时 Node v25.2.1 脚本（无 npm 依赖，原始 WebSocket 连 CDP；未入库，收尾删除）。`Emulation.setDeviceMetricsOverride` 固定 **1418×802、DPR 1**；证据 JSON `snapshots[*]` 确认 `innerWidth/innerHeight/dpr`。`Browser.getVersion` 分别为 `Chrome/153.0.8010.53`、`Edg/159.0.4402.78`（userAgent 中也带 HeadlessChrome/Edg 标识）。
- 真实输入：
  - `Input.dispatchMouseEvent`（mouseMoved/mousePressed/mouseReleased）点击 canvas UI 的侧栏「对话」、`新会话`、composer。
  - 点击 composer 后隐藏 `<textarea>` 为 focused；每条用户消息用**一次** `Input.insertText` 注入（`READ_CASE…` 61 个 UTF-16 单元；`RESTART_CASE…` 40 个）。`snapshots[read-case-typed].textarea` 为 `valueLength:61, selectionStart:61, selectionEnd:61, focused:true`；`snapshots[restart-second-typed].textarea` 为 `valueLength:40, selectionStart:40, selectionEnd:40, focused:true`。页面只读 hook 记录每次输入 1 个 `beforeinput` + 1 个 `input`，以及与 stub user 文本一致的 content。
  - `Input.dispatchKeyEvent`（rawKeyDown + keyUp，Enter，VK 13）发送消息。
  - 刷新使用 `Page.reload {ignoreCache:true}`；重启后重新打开页面使用 `Page.navigate` 到新 CLI origin。没有伪造 storage/cookie/token；`POST /v1/auth/session` 是页面真实执行的本地 owner bootstrap。
- 只读网络观测：`Network.requestWillBeSent`、`requestWillBeSentExtraInfo`（仅 Authorization 的存在/方案/SHA-256 前缀，不保存原文）、`responseReceived`（仅安全响应头子集）、`dataReceived`、`loadingFinished`、`loadingFailed`；对 `/v1/auth/session` 的响应体在 Node 内存中解析 token 后只保存 `tokenLength` 与 `tokenSha256Prefix`，token 原文从未写入证据。对 sessions/messages/turns 响应体保存完整 JSON（不含 token）。
- 存储与泄漏扫描：在 14 个时点读取 `localStorage`/`sessionStorage` 的 key、`document.cookie`、页面 URL 与 resource URL，与内存中的 stub key 及三次 bootstrap 发出的 token 原文比对；只记录 key 名、cookie 长度、泄漏计数。
- 截图：`Page.captureScreenshot` 的原始 canvas 页面 PNG（1418×802）。AppShell 是 canvas，**UI 文案/工具卡/审批按钮/Token 用量均由截图目视判断，未做 DOM/AX 文案断言**；DOM 仅用于 canvas 存在/尺寸、隐藏 textarea 状态、storage/cookie/URL、资源 URL 与网络/console 观测。
- SQLite：CLI 全部停止后，把 `data/chiron.db`、`-wal`、`-shm` 复制到临时 `dbcheck/`，用 Python `sqlite3` 以 `file:...?mode=ro` 打开副本查询（证据 `db.openMode="read-only"`），业务库从未被查询连接写入。

### 3.4 每个浏览器的操作序列

1. 打开首启 origin → 等待 canvas/`chiron-web` 隐藏加载状态 → `POST /v1/auth/session` 200 → `GET /v1/sessions` 200（空库）。
2. 点「对话」→「新会话」→ `POST /v1/sessions` 201 → `GET /v1/sessions` 与 `GET /v1/sessions/{id}/messages` 200（空）。
3. 输入并发送 `READ_CASE …` → `POST .../messages` 201 → `GET /v1/events` 200 → `POST .../turns` 开始 → stub 收到请求 #1（返回两个 tool calls）→ 两个工具执行 → stub 收到请求 #2（messages 末尾两个 tool result）→ 在 3s 延迟期间向上滚动约 120px 后截图 `read-tools` → stub 返回最终文本、`POST .../turns` 200 completed、300/80 → 截图 `read-final`。
4. `Page.reload` → 等待新页面的 `POST /v1/auth/session` 200、`GET /v1/sessions` 200、`GET /v1/sessions/{id}/messages` 200（5 条）→ 截图 `reloaded-home` → 点「对话」→ 截图 `reloaded`（底部）/`reloaded-top`（滚到顶）→ 滚回底部。
5. 终止首启 CLI → 用同一 data/workspace 启动第二 CLI 并 health → `Page.navigate` 到新 origin → 等待 bootstrap + sessions/messages 200（同样 5 条）→ 点「对话」→ 截图 `restart`（底部）/`restart-top`（顶部）→ 滚回底部。
6. 输入并发送 `RESTART_CASE …` → `POST .../messages` 201 → `GET /v1/events` 200 → `POST .../turns` → stub 收到请求 #3（messages 为旧的 5 条 + 新 user）→ 文本回复、completed、55/22 → 截图 `second-turn`。
7. 读取 stub 最终 state；停止第二 CLI；执行只读 SQLite 核对；停止 stub；`Browser.close`；收集 cleanup 与日志。

## 4. 结果

### 4.1 自动化检查与结果摘要

- 两浏览器各 **57/57** 项检查通过（`checks` 全 true，`overallPassed=true`；`fatalError=null`）。检查涵盖：release 静态资源 200、三次 bootstrap 无 Authorization、创建会话 201、首回合 200/completed/300-80/4 条消息角色、同消息两 tool calls、第二上游请求含两个 tool results、工具结果落库、无审批请求、刷新/重启后的 sessions/messages 200 与 5 条角色/内容一致、刷新后重启前无额外 turns、重启 health 通过、重启后同一单会话、第二回合 200/completed/55-22、第三上游请求上下文含旧 5 条+新 user、上游 Bearer 校验、无 stub key 进入请求体、客户端存储无 secret、无 4xx/5xx、无 console.error/异常/窗口错误/未处理 rejection/Log error、无异常 loading failure、DB 1 会话/7 消息/2 回合、工作区文件未变等。
- 首回合 turn 响应 `status:"completed"`，`input_tokens:300, output_tokens:80`，`messages` 角色 `[assistant, tool, tool, assistant]`；最终 assistant 为 155 字符并包含 `READ_CASE_FINAL_OK`。
- 第二回合 turn 响应 `status:"completed"`，`input_tokens:55, output_tokens:22`，`messages` 角色 `[assistant]`；最终 assistant 文本逐字符等于 `重启后第二轮成功：CLI 用同一 data-dir 重新启动，历史会话仍在，新消息已得到新的助手回复。RESTART_SECOND_TURN_OK`。
- stub 请求记录（两浏览器相同）：#1 `responseKind=read_tools`、messages 角色 `[user]`、toolNames 含 `list_files/read_file/write_file`、`toolCalls` 2 个、usage 120/30；#2 `responseKind=read_final`、messages 角色 `[user, assistant, tool, tool]`、两个 tool 内容分别为目录列表 JSON（261 字符）与 71 字符预置文件内容、usage 180/50；#3 `responseKind=restart_text`、messages 角色 `[user, assistant, tool, tool, assistant, user]`、最后一个 user 为 `RESTART_CASE…`、usage 55/22。全部 `authorizationPresent=true, authorizationScheme=Bearer, authorizationBearerOk=true, requestBodyContainsApiKey=false`。

### 4.2 Token 用量在刷新/重启后的表现（如实记录）

| 时点 | 截图中的 Token 用量 | 说明 |
| --- | --- | --- |
| 首回合完成后、刷新前 | **可见** `Token 用量: 300 输入 / 80 输出` | `read-final` 截图 |
| `Page.reload` 后 | **不可见**（无该行） | `reloaded` / `reloaded-top` 截图；`ChatState::invalidate_messages` 在 hydration/重新加载时清空 `usage` |
| 停止 CLI 并重启、重新打开页面后 | **不可见**（无该行） | `restart` / `restart-top` 截图；同样经 hydration 清空 |
| 重启后第二回合并发完成后 | **可见** `Token 用量: 55 输入 / 22 输出` | `second-turn` 截图；仅新回合的用量 |

结论：**当前实现不持久化 Token 用量**；刷新/重启后清空。这是当前代码（`ChatState::usage` 仅在完成回合时写入内存，并在 hydration/加载/切换会话时清除）的预期行为，不是回归；但它意味着刷新后丢失上一回合的用量展示。本轮的截图与状态恢复验证符合该设计。

### 4.3 只读工具（两个调用）在真实浏览器中的表现

- `read-tools` 截图（Chrome/Edge）在同一屏显示：用户消息 `READ_CASE…`、`工具调用 list_files`（参数 `{"path":".","depth":2}`、结果目录 JSON，含 `alpha.txt`、`notes/`、`notes/read-target.txt`）、`工具调用 read_file`（参数 `{"path":"notes/read-target.txt"}`、结果 `CHIRON_READ_TARGET_7f3a9c2e 只读工具预置文件` / `第二行：READ_ONLY_FILE_CONTENT_MARKER`）。两张卡右上均为绿色「调用成功」，**没有「批准/拒绝/编辑」按钮**；下方 composer 仍显示「停止」与「正在生成回复…」（截取时最终文本尚未返回，因此两张都是临时工具卡）。
- 最终 `read-final` 截图（两浏览器）显示 Token 用量 300/80、两条持久化 `工具` 消息（目录 JSON 与文件内容）以及最终 `助手` 文本（含 `READ_CASE_FINAL_OK`）。
- 首回合结束后，临时工具卡被清除，转录替换为持久化消息：`user, assistant(空 content 的 tool-call 消息), tool(listing), tool(file), assistant(final)`。其中 assistant 的 tool-call 消息 content 为空，故刷新后在 UI 中呈现为一个空的「助手」气泡（见 §6 观察）；工具调用的名称/参数不随历史消息重新显示。

### 4.4 刷新恢复与重启恢复（消息正文/角色 + 截图）

- 刷新后 `GET /v1/sessions/{id}/messages` 200，`data.items` 共 **5** 条，顺序为：
  1. `user`（61 字符，`READ_CASE…`）
  2. `assistant`（content 空）
  3. `tool`（261 字符，list_files JSON）
  4. `tool`（71 字符，预置文件内容）
  5. `assistant`（155 字符，final）
- 重启 CLI 后，新 origin 上的 `GET /v1/sessions` 返回同一个 `data.items[0].id`（Chrome `sess_cb6fc6302eb9e7f937b71de7fe836d7c`；Edge `sess_35e44cd769b7b66377b0229175a13854`），`GET /v1/sessions/{id}/messages` 同样 5 条、角色/内容与刷新后逐项相等（驱动 `sameRoleContent`，API 与 DB 三方一致）。
- 截图：`reloaded-top` 显示 user + 空 assistant + 两条 tool；`reloaded`（底部）显示两条 tool + 最终 assistant；`restart-top`/`restart` 为重启后同样的两段视图。两浏览器各自的 reload 与 restart 截图内容相同（同一数据、不同 origin；origin/请求差异见证据 JSON），这是预期结果。
- 刷新后到重启前没有新的 `POST .../turns`（检查 `noTurnsBetweenReloadAndRestart=true`），说明恢复来自数据库读取而非重放回合。

### 4.5 重启后第二回合

- 重启后点击 composer，`Input.insertText` 输入 `RESTART_CASE…`；`POST /v1/sessions/{id}/messages` 201，随后自动 `POST .../turns` 200 completed。
- stub 的第三次上游请求 messages 角色 `[user, assistant, tool, tool, assistant, user]`，包含前一轮恢复的 5 条上下文与新用户消息；stub 返回 `restart_text` 文本 SSE，usage 55/22。
- `second-turn` 截图显示 `Token 用量: 55 输入 / 22 输出`、新用户消息与新助手回复（`RESTART_SECOND_TURN_OK`）；旧 transcript 仍在其上方。重启后可用性成立。

### 4.6 SQLite 只读核对、工作区与清理证据

- 每次运行在 CLI 第二次停止后复制 DB 文件并以 `mode=ro` 查询：`openMode="read-only"`、`PRAGMA integrity_check=["ok"]`、`user_version=4`、`sessions` 1 条、`messages` 7 条（角色 `user, assistant, tool, tool, assistant, user, assistant`）、`turns` 2 条：`completed 300/80` 与 `completed 55/22`；`run_events` 顺序为 `usage, tool_call, tool_call, tool_result, tool_result, text, text, text, usage, done, text, text, usage, done`。两浏览器相同。
- 工作区最终文件仍只有初始的 `alpha.txt`（26 B）与 `notes/read-target.txt`（95 B），内容/哈希未变；只读工具没有改写文件。
- 清理（两浏览器）：`Browser.close` 后浏览器退出码 0；两次 CLI 与 stub 均由驱动终止（`SIGTERM`，`timedOut:false`）；每个 run 目录包含 data/workspace/profile/logs/shots，收尾递归删除且 `runRootRemoved=true`；临时 stub/CDP 驱动/日志在报告写入后整体删除（见 §9）。证据 JSON/PNG 是唯一保留物。

## 5. 网络、console、存储与安全证据

### 5.1 浏览器网络（两浏览器各 26 个请求）

| 方法 + 路径（`pathname`） | 次数 | 状态 / 结果 |
| --- | ---: | --- |
| `GET /`、`GET /chiron_web.js`、`GET /chiron_web_bg.wasm` | 各 3 | 每次页面加载各 1 次，均 200（首开、刷新、重启后重新打开） |
| `POST /v1/auth/session` | 3 | 均 200；三次都**没有** Authorization（本地 owner bootstrap） |
| `GET /v1/sessions?limit=100&offset=0` | 4 | 均 200（初始、创建后刷新、Page.reload 后、重启后） |
| `POST /v1/sessions` | 1 | 201（body `{"title":""}`） |
| `GET /v1/sessions/{id}/messages` | 3 | 均 200（新建后、Page.reload 后、重启后） |
| `POST /v1/sessions/{id}/messages` | 2 | 均 201（两条用户消息） |
| `GET /v1/events?session_id={id}` | 2 | 均 200 `text/event-stream`；回合完成后由 UI 关闭，CDP 收尾为 `canceled:true, net::ERR_ABORTED`（预期） |
| `POST /v1/sessions/{id}/turns` | 2 | 均 200、`application/json`；completed 300/80 与 completed 55/22 |
| **合计** | **26** | **23×200 + 3×201；0 个 4xx/5xx** |

- 2 个 `Network.loadingFailed` 均为 `/v1/events` 的 200 后主动关闭（Chrome 数据事件 7 + 4 次、2,253 + 760 data 字节；Edge 6 + 4 次、2,253 + 760 data 字节），排除后 `abnormalLoadingFailures=[]`。这与前几轮报告一致：`run_turn` 最终响应返回后 UI drop 事件流，不是失败。
- 受保护请求全部使用 `Authorization: Bearer`：Chrome 三阶段 header SHA-256 前缀分别 `1e1194f314901adf` / `62b891c56c4cbd2d` / `96d56efe773ae0b2`；Edge 分别 `5b4c1566ba69ce7a` / `5e8ac3f9eb96889c` / `6bdfc55d8622bc10`。每次刷新/重新打开都执行新的 bootstrap，token 原文不持久化；同一阶段内所有受保护请求指纹唯一。Chrome 三次 bootstrap 返回 token 长度均为 71，token 的 SHA-256 前缀分别为 `f7ef73fb3cc9bafd` / `80e1937171f7f394` / `e406525375f98038`；Edge 为 `f6121432f4d02d65` / `7821f65d40a2d9de` / `c99102de1eef1969`。这些只是指纹，不是 token。
- 对 `GET /v1/sessions`/`messages`/`turns` 的响应体均通过 `Network.getResponseBody` 捕获并解析（JSON 内嵌在证据中）；`/v1/auth/session` 只保存用户、token 长度/指纹和 `rawChars`。

### 5.2 console / 异常 / 日志

| 检查项 | Chrome | Edge |
| --- | --- | --- |
| `Runtime.consoleAPICalled` 总数 | 27（9 × 3 次页面加载；每次 4 info + 5 warning） | 27（同构） |
| `console.error` | **0** | **0** |
| `Runtime.exceptionThrown` | **0** | **0** |
| 页面 hook `error` / `unhandledrejection` | **0 / 0** | **0 / 0** |
| `Log.entryAdded` | 3 条 warning（3 次页面加载各 1 条 `powerPreference`），0 error | 同左 |
| HTTP 4xx/5xx | **0 / 0** | **0 / 0** |
| 非预期 loading failure | **0** | **0** |

- 27 条 console 中的 5 条 warning 与上轮相同，为 mono 字体缺失（DejaVu Sans Mono、gpui-kit-font-that-is-not-installed、Noto Sans Mono、Liberation Mono、Ubuntu Mono）；4 条 info 为 wasm 启动、同源 browser client ready、WebGPU context 初始化、Browser graphics 初始化成功。每次 reload/重新打开都会重新产生这 9 条已知日志。
- 页面 hook 每次注入只读监听 `error`/`unhandledrejection`/`beforeinput`/`input`/`keydown`，不修改 DOM/UI 状态；两次消息输入各记录 1 个 `beforeinput` + 1 个 `input`（data 长度 61/40），Enter 各 1 个 keydown。刷新/重启的 `reloaded-top`/`restart-top` 快照中 hooks 随新文档重置，无 error/unhandled。

### 5.3 Token / storage 与密钥隔离

- 两浏览器各 14 个时点的存储审计（`evidence.storageAudits`）全部：`localStorageKeys=[]`、`sessionStorageKeys=[]`、`cookieLength=0`（这里是 JS 可见的 `document.cookie`；本轮未单独枚举 httpOnly cookie jar，但 gateway 的 `/v1/auth/session` 路由没有 `Set-Cookie`，页面也只把 token 保存在内存 client 中）、`storageLeakCount=0`、`resourceLeakCount=0`；页面 URL 为 origin 根路径，无 query/token。三次 bootstrap 的 token 原文（71 字符）与每次运行随机生成的 stub dummy key 均未出现在 localStorage/sessionStorage、`document.cookie`、URL、资源 URL。
- 最终证据 JSON 递归扫描：`stubKeyInEvidence=false`、`issuedTokensInEvidence=0`；CLI/stub 日志中 `logsContainStubKey=false`；stub 所有请求 `authorizationBearerOk=true` 且 `requestBodyContainsApiKey=false`。证据只保存 token 长度、SHA-256 前缀与 Authorization 指纹。

## 6. 截图

Chrome 153：

![Chrome 只读工具：两个工具卡均在生成中，无审批按钮](browser-e2e-persistence-chrome-read-tools.png)

![Chrome 首回合最终：Token 用量 300/80、两条工具消息与最终回复](browser-e2e-persistence-chrome-read-final.png)

![Chrome Page.reload 后文档顶部：user、空 assistant、两条 tool 消息，无 Token 用量](browser-e2e-persistence-chrome-reloaded-top.png)

![Chrome Page.reload 后文档底部：两条 tool 消息与最终 assistant，无 Token 用量](browser-e2e-persistence-chrome-reloaded.png)

![Chrome 重启 CLI 后重新打开：恢复的同一转录（顶部视图）](browser-e2e-persistence-chrome-restarted-top.png)

![Chrome 重启后第二回合：Token 用量 55/22、新 user 与 RESTART_SECOND_TURN_OK](browser-e2e-persistence-chrome-second-turn.png)

Edge 159：

![Edge 只读工具：两个工具卡，无审批按钮](browser-e2e-persistence-edge-read-tools.png)

![Edge 刷新后底部：恢复的 tool 与最终 assistant，无 Token 用量](browser-e2e-persistence-edge-reloaded.png)

![Edge 重启后第二回合：Token 用量 55/22 与新回复](browser-e2e-persistence-edge-second-turn.png)

> 各浏览器还保存了 `-read-final.png`、`-reloaded-top.png`、`-restarted.png`、`-restarted-top.png`，全部在 `reports/`。Chrome 的 reloaded 与 restarted 截图在像素/哈希上相同（同一持久化数据渲染）；Edge 同样如此，是不同 origin 读取同一恢复状态的结果。

## 7. 发现、根因与处理

1. **未发现本任务允许范围内需要修复的产品 bug**；因此没有任何源码改动。只读工具、刷新恢复、CLI 重启恢复、重启后第二回合与只读 SQLite 对账全部符合当前设计。
2. **观察（未修复，根因在范围外/需要协议设计）— 持久化 transcript 不显示工具调用名称与参数。** 回合响应与 DB 中 assistant 的 tool-call 消息 `content` 为空；`ChatState`/`MessageSummary` 只含角色与正文，刷新后 UI 把该消息渲染成一个空的「助手」气泡，工具名称/参数只在生成期间的临时工具卡里出现，工具结果则以 `tool` 消息保留。根因位于 gateway 的消息投影/客户端消息 DTO 不携带 `tool_calls` 元数据（本任务不得修改 gateway/store），因此本轮仅记录证据（`reloaded-top` 截图与 DB 角色），未修复。
3. **Token 用量不持久化（当前设计的已知缺口）。** 刷新/重启后上一回合的 300/80 消失，第二个回合只显示 55/22；代码在 hydration/重新加载/切换时清空内存 `usage`。任务要求如实记录，已验证；未改源码。
4. **等待审批时刷新（可选探索）未执行。** 时间用于保证上述主链路与 Edge 复跑；未为此扩展 stub/驱动或修改 UI。静态事实：网关没有列出 pending approval 的 GET 路由，`/approvals/{call_id}` 只有 POST 决定；页面 hydration 只恢复已落库消息，不恢复 SSE/临时审批卡。因此刷新后待审批回合是否能在 UI 中恢复属于**未验证风险**（重点候选缺口），不在本轮结论内。
5. **同一 assistant 消息的多个 tool_calls 是顺序执行而非并行。** 运行时逐个调用并逐个 emit/落库；本报告覆盖「多个只读工具调用」，不声称覆盖并行执行、并发审批或跨工具取消。
6. **调试驱动问题（非产品）**：临时驱动的变量作用域与 token 分组/网络记录写入 bug 在正式取证前修复，相关失败运行的临时目录已清理，未纳入正式证据；正式 Chrome/Edge 运行各一次，均完整通过。

## 8. 验证命令与真实计数

| 命令（`rust/` 下执行，或有说明除外） | 结果 | 墙钟 |
| --- | --- | ---: |
| `powershell -NoProfile -ExecutionPolicy Bypass -File rust/crates/chiron-web/scripts/build-wasm.ps1 -BuildProfile release`（仓库根） | 退出 0；cargo `Finished release profile ... in 1.33s`；wasm/js/index 哈希见 §2.1 | 4.98s |
| `cargo build --manifest-path rust/Cargo.toml -p chiron-cli`（仓库根） | 退出 0；`chiron-cli 0.1.0` | 6.26s |
| `cargo fmt -p chiron-ui -p chiron-web -p chiron-client -p chiron-cli -- --check` | 退出 0 | 2.92s |
| `cargo test -p chiron-ui` | **136 passed；0 failed**；doc tests 0 | 10.12s |
| `cargo test -p chiron-web` | **10 passed；0 failed**；doc tests 0 | 7.59s |
| `cargo test -p chiron-client` | **82 passed；0 failed** + **1 doctest passed**（lib 34 + approvals 8 + gateway_integration 4 + http_client 13 + messages 7 + sse 9 + turns 7）；doc tests 0 failed | 48.65s |
| `cargo test -p chiron-cli` | **41 passed；0 failed**（lib 23 + tests/cli.rs 6 + tests/serve.rs 12）；doc tests 0 | 56.15s |
| `cargo clippy -p chiron-ui -p chiron-web -p chiron-client -p chiron-cli --all-targets -- -D warnings` | 退出 0，无 warning | 190.04s |
| `cargo clippy -p chiron-web -p chiron-client --target wasm32-unknown-unknown --all-targets -- -D warnings` | 退出 0 | 9.10s |
| `cargo clippy -p chiron-ui --target wasm32-unknown-unknown --lib -- -D warnings` | 退出 0 | 6.31s |
| `cargo clippy -p chiron-ui -p chiron-web -p chiron-client --target wasm32-unknown-unknown --all-targets -- -D warnings` | **失败（101）**：`chiron-ui` 的 **test** 目标因既有 `FakeClient` 使用 `#[async_trait]`（Send future）与 wasm 的 `?Send` trait 不兼容，在 `chat.rs:2171` 报 E0053；与本轮证据改动无关，未改测试代码；正常 wasm lib 与 web/client all-targets 已分别通过 | 36.43s |

- 以上测试总数：136 + 10 + 82 + 1 + 41 = **270 passed；0 failed**（另 doc 0 failed）。
- 未运行全 workspace `cargo test`/`cargo clippy`/`cargo fmt --all`（gateway/Cargo.lock 正被并行修改，范围外；本轮无源码改动，且任务明确不运行全 workspace fmt）。

## 9. 清理状态

- 两个正式运行的浏览器均通过 CDP `Browser.close` 关闭，退出码 0；独立 profile 随整个 run 目录删除（`runRootRemoved=true`，`runRootExistsAfterCleanup=false`）。
- 首启/重启 CLI 与 stub 均由驱动终止：`cliFirstExit`/`cliSecondExit`/`stubExit` 均为 `SIGTERM` 且 `timedOut:false`。运行后按命令行与端口检查无残留的 `chiron-cli`/stub/headless Chrome/Edge 进程（不触碰系统里原本的其他 Chrome/Python 进程）。
- 正式运行结束后，临时 `%TEMP%\chiron-browser-e2e-persistence` 下的 `stub.py`、`driver.mjs`、`cargo-logs/`、早期调试 run 目录与端口文件全部删除；未提交任何临时 stub、driver、日志、SQLite 副本或大产物。`rust/crates/chiron-web/dist/` 保持 ignored。
- 其他 agent 并行修改的 gateway/Cargo.lock 未由本任务验证或清理。

## 10. 未验证项与残留风险

- **等待审批时刷新/重启**（§7.4）未做运行时探索；已知 UI 没有从历史恢复审批卡的路径，属于候选缺口，不能据本轮声称已支持。
- **多个 tool_calls 的并行执行**未验证；运行时按顺序执行，本轮的「多个只读工具调用」不等价于并行。未覆盖并发工具失败/取消、未知工具、非法参数、工具超时。
- 持久化回合使用**只读工具回合**（任务允许 read 或 write_file+approve）；本轮没有再次验证 write_file/approve 的刷新恢复（上一轮 tools smoke 已覆盖审批本身）。
- CDP 无法获取 `/v1/events` 完整流式 body；本轮 SSE 消费证据由 `/v1/events` 200 与数据字节数、stub 上游 chunk/usage、`/turns` 响应、截图与 DB 组合。未验证真实外部 LLM/TLS/重试/超时/代理。
- 仅 Windows headless Chrome 153 / Edge 159（WebGPU 成功路径），视口固定 1418×802、DPR 1；未测试 Firefox/Safari/WebKit、macOS/Linux、真实带 GPU 的桌面窗口、WebGL2 fallback、真实 IME composition（输入用 `Input.insertText`）、高 DPI/缩放、窄移动视口、触摸、RTL。
- AppShell 是 canvas：工具卡、审批按钮、Token 用量为截图目视结论；未做 DOM/AX 文案断言，未验证屏幕阅读器。浏览器存储审计只读取 `document.cookie`（JS 可见）；未用 CDP `Network.getAllCookies` 单独枚举 httpOnly cookie jar（静态检查确认 gateway 未下发 `Set-Cookie`）。
- 构建是热缓存增量 release（4.98s），不是冷构建；未做 wasm 体积/性能优化。
- 未用真实 appdata 或生产数据；本轮只验证临时目录、临时工作区与一次性 stub。

## 11. 证据文件（本轮新增，均在 `reports/`，未提交）

| 文件 | 字节 | SHA-256 | 说明 |
| --- | ---: | --- | --- |
| `browser-e2e-persistence-smoke.md` | 本报告 | — | 方法、结果、网络/DB/截图、发现与风险 |
| `browser-e2e-persistence-chrome.json` | 132,062 | `386f3732b730c771dab1f744bed6ade32364219f568e275822fd6fb3aa7eb018` | Chrome 完整证据：57 checks、26 请求、3 次 bootstrap 指纹、3 次 stub 上游、turn1/turn2、reload/restart、DB、清理、人工截图复核 |
| `browser-e2e-persistence-chrome-read-tools.png` | 88,823 | `f45d05fc7816b40988ead13bfb3accd2061276228cd8bdcb033a641a6f4a01ed` | Chrome 生成中：两个只读工具卡与结果，无审批按钮 |
| `browser-e2e-persistence-chrome-read-final.png` | 97,113 | `b9c8a2cec21986e3ec250e2136798e3e065215879054b7d2f090a1891d80f6a9` | Chrome 首回合最终：Token 300/80、工具消息与最终回复 |
| `browser-e2e-persistence-chrome-reloaded-top.png` | 88,725 | `bb2ee9eedb3f61f1b147b611d5ec99b4b6fd0a2b550e59bfc977cc57afec8194` | Chrome 刷新后顶部视图：user、空 assistant、两条 tool，无用量 |
| `browser-e2e-persistence-chrome-reloaded.png` | 95,097 | `3628a3f4e68b7b4342393e19aaa45e368f8b858887078d13be044309d899ac77` | Chrome 刷新后底部视图：tool 与最终 assistant，无用量 |
| `browser-e2e-persistence-chrome-restarted-top.png` | 88,725 | `bb2ee9eedb3f61f1b147b611d5ec99b4b6fd0a2b550e59bfc977cc57afec8194` | Chrome 重启后顶部视图（与刷新后同数据同渲染） |
| `browser-e2e-persistence-chrome-restarted.png` | 95,097 | `3628a3f4e68b7b4342393e19aaa45e368f8b858887078d13be044309d899ac77` | Chrome 重启后底部视图 |
| `browser-e2e-persistence-chrome-second-turn.png` | 103,562 | `420f5317176140ebf90a2d205c048eb3fb19b919c559c2a0cebefb66bde9e8c3` | Chrome 重启后第二回合：Token 55/22 与新回复 |
| `browser-e2e-persistence-edge.json` | 131,983 | `d1bf3ba813006420ce5f31a66683df395588fe2ff986395a4a2edece8533b3d6` | Edge 完整证据（57 checks） |
| `browser-e2e-persistence-edge-read-tools.png` | 88,810 | `4b11f2e9a4e4a8cf4d0ed784a4c3cf2d1bef7c4658a2b687d19022db5541e872` | Edge 生成中：两个只读工具卡，无审批按钮 |
| `browser-e2e-persistence-edge-read-final.png` | 97,098 | `69838d1cab3b84135732308ed43e0f6394ac5ec337853d52270b88e97d0a53e1` | Edge 首回合最终 |
| `browser-e2e-persistence-edge-reloaded-top.png` | 88,732 | `9b4c9465058b5f5f570968433b27e4c8bd0bea8887c986042961cd901d5875f3` | Edge 刷新后顶部视图 |
| `browser-e2e-persistence-edge-reloaded.png` | 95,093 | `ebf3b77c614e8f6b8cb52fc10ccf6d6f9ae430f294680e3afb215ddb7c8b4e5b` | Edge 刷新后底部视图 |
| `browser-e2e-persistence-edge-restarted-top.png` | 88,732 | `9b4c9465058b5f5f570968433b27e4c8bd0bea8887c986042961cd901d5875f3` | Edge 重启后顶部视图 |
| `browser-e2e-persistence-edge-restarted.png` | 95,093 | `ebf3b77c614e8f6b8cb52fc10ccf6d6f9ae430f294680e3afb215ddb7c8b4e5b` | Edge 重启后底部视图 |
| `browser-e2e-persistence-edge-second-turn.png` | 103,486 | `7a532ba517f005782504c88d367871b17ce3249dc8bf4768d2a8399197a0e74d` | Edge 重启后第二回合 |

- JSON 内的 `manualVisualReview` 记录对上述 canvas 截图的目视结论；`allScreenshots` 记录所有临时截图（仅精选复制入库）；`cleanup` 记录进程/目录清理状态。
- 复现需要重新编写临时 stub 与 CDP 驱动（未入库）；关键参数（模型名、用户文本、stub SSE 内容、端口、data/workspace、浏览器路径、视口）已在 §2–§4 完整记录。
