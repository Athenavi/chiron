# 真实浏览器工具审批闭环 E2E 报告（Chrome 153 / Edge 159）

- 日期：2026-12-30（Asia/Shanghai）；浏览器 CDP 运行时段为 UTC `2026-12-29T23:49:32Z–23:50:55Z`。
- 基线：分支 `gpui-kit`，HEAD `5c2581b3e010c013f8052c2ffc7da386b39a90866314719688875a7f41ba4ef6`（`refactor(engine): share workspace tools with CLI and show token usage`）；任务开始时工作区干净，结束时源码范围哈希与开始时一致。
- 允许范围：`rust/crates/chiron-web/**`、`rust/crates/chiron-cli/**`、`rust/crates/chiron-ui/**`，以及仅为真实工具/审批 bug 所需的 `rust/crates/chiron-engine/src/workspace.rs` 相关改动；本轮**未修改任何源码**（包括 UI/engine），只新增 `reports/browser-e2e-tools-*` 证据。未改动 gateway/client/desktop/store、根 `Cargo.toml`、docs、`.gitignore`；未 commit/checkout/stash；`rust/crates/chiron-web/dist/` 保持被忽略。
- **结论：通过。** Chrome 153 与 Edge 159 均在最新 release wasm + 真实 `chiron-cli serve --web-dir ... --workspace ...` + 本地 OpenAI-compatible SSE stub 下，用 headless + 原始 CDP 的真实鼠标/键盘/`Input.insertText` 完成 **Edit、Reject、Approve、Stop(cancel)** 四条路径；每浏览器 4 个全新会话，场景检查全部通过，工作区文件、上游请求、浏览器网络与 SQLite 相互一致。
- **发现一个真实但位于范围外的上游缺陷**（§7.1）：在真实 Textarea 中 `Ctrl+A` 后一次性替换整段 JSON、且新旧文本共享前缀时，`gpui-platform_web 0.3.0` 的输入镜像 diff 会从 GPUI 草稿中丢掉公共前缀，导致「参数不是合法的 JSON」且不发出审批请求。根因在第三方 crate，本轮未改源码；最终 Edit 流程改用 `Ctrl+A → Backspace → 逐字符真实输入` 后完整通过。失败证据与根因线索已保留。

| 浏览器 | 版本 | 视口 (DPR 1) | Edit | Reject | Approve | Stop | 场景检查（各场景） | 全局检查 | console.error / 异常 / 404 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Chrome | 153.0.8010.53 | 1418×802 | 通过 | 通过 | 通过 | 通过 | 47/47、39/39、39/39、14/14 | 通过 | 0 / 0 / 0 |
| Edge | 159.0.4402.78 | 1410×805 | 通过 | 通过 | 通过 | 通过 | 47/47、39/39、39/39、14/14 | 通过 | 0 / 0 / 0 |

> 场景检查数包含末尾附加的 SQLite 对账检查（`db_*`）；运行日志中的阶段计数为 41/41、33/33、33/33、10/10（DB 检查之前）。

## 1. 源码完整性

- 开始时 `git status --short --branch` 只有分支行，HEAD `5c2581b`。
- 以下是构建前（23:40Z 前）与全部验证/测试后（浏览器、cargo 测试和报告写入前）的目录聚合 SHA-256；口径：每个目录排除 `dist/`、`target/`，按相对路径排序，对 `"<文件 SHA-256>  <相对路径>"` 行以 LF 连接后取 SHA-256。**全部一致。**

| 范围 | SHA-256（构建前 = 最终） |
| --- | --- |
| `rust/crates/chiron-ui` | `29c9c5a5193fbbc12bf118afaee958f60ca202720859f24524be955fb0c13b8c` |
| `rust/crates/chiron-web`（排除 dist） | `e11b0acc5f2af99305d1a5cdf0c67609925ce0b288c691710361c13020109c4d` |
| `rust/crates/chiron-cli` | `15b85da05413711e7ca8e0e6d1314cdb22fae03eb3d920a5c1feafb8f2cc70ad` |
| `rust/crates/chiron-engine` | `d29bf49ae46b7be4f3a453654603489f61d362e53bc10608dc32f3f73c281477` |
| `rust/crates/chiron-gateway` | `b45c0adac24da31d50db88b1d1abb11ae6f74e93e612281d1d17e4084871b79c` |
| `rust/crates/chiron-client` | `d8efb1d6bfbf25874ae9d16a24d3444458802ae2bf7d7f8eb72ecd2f4f7eb671` |
| `rust/Cargo.lock` | `edc8b65d42e4077787e838183c25111a8dc20e03a75a9e20884f8fa8d57dea50` |
| `rust/crates/chiron-web/scripts/build-wasm.ps1` | `dddcb3f2afeaf63278ceac9cc7aa76c1fcb91918029b24d4c850f8ec69ed1c0b` |

- 收尾时 `git status` 出现其他 agent 并行修改的**范围外**文件（`.gitignore`、`frontend-vue/src/views/SkillsView.vue`）；非本任务所为，未触碰/回退。本任务唯一在库新增为 `reports/browser-e2e-tools-*`。

## 2. Release wasm 构建与 CLI

### 2.1 `chiron-web` release dist

```powershell
# 仓库根 D:\desket\compare\chiron
powershell -NoProfile -ExecutionPolicy Bypass -File rust/crates/chiron-web/scripts/build-wasm.ps1 -BuildProfile release
```

- 成功退出码 0；成功运行的 PowerShell 墙钟 **4.39s**，cargo 输出 `Finished release profile [optimized] target(s) in 0.72s`，随后 wasm-bindgen 与页面复制完成（`[chiron-web] done, output directory: ...\dist`）。
- 说明：这是**带已有依赖/编译缓存的增量 release 构建**；更早一次调用在 cargo 已输出 `Compiling chiron-ui` 后被外层 PowerShell 的 stderr 处理中断，未产生可引用结果；随后成功运行只耗时 0.72s cargo。未启用 wasm-opt/LTO/strip。

| `dist/` 文件 | 字节 | MiB | SHA-256 |
| --- | ---: | ---: | --- |
| `chiron_web_bg.wasm` | 25,302,047 | 24.1299 | `53c9026991f7c70f87e4e8a89e7017e27e039e3b663b038e2b4445bbfe5df169` |
| `chiron_web.js` | 176,091 | 0.1679 | `ad4f353b4e2d6fc9410dcc4b9c46c88c8f0621203c66d6c6e1d859fd9a5569c3` |
| `index.html` | 3,988 | 0.0038 | `eb72efda4a15c7eee3d585c1b61d65d7f42b27e843a1cd1690e0994537a757c8` |
| **合计** | **25,482,126** | **24.302** | |

- wasm 较上一轮 release（`reports/browser-e2e-cli-smoke.md` 的 25,298,065 B）增加 3,982 字节；JS 大小相同、哈希同上一轮；`index.html` 哈希不变。
- 参考压缩体积：Python `gzip.compress(wasm, 6, mtime=0)` = **7,061,361 字节（6.7342 MiB）**；CLI 静态托管未压缩。
- cargo 原始产物 `rust/target/wasm32-unknown-unknown/release/chiron_web.wasm`：27,096,946 字节，SHA-256 `bda48cea211bc31586c69306e5a9f6467303e4324b3dccd41cfe374214323320`。

### 2.2 CLI

- `cargo build -p chiron-cli --manifest-path rust/Cargo.toml` 退出码 0（墙钟 0.51s，cargo 0.37s）；`rust/target/debug/chiron-cli.exe --version` → `chiron-cli 0.1.0`。浏览器验证使用该 **debug 二进制**（最新 HEAD 源码构建）；之后的 `cargo test/clippy` 会刷新 target 下同名产物，但最终 E2E 运行使用的是同一 HEAD 源码的该二进制。
- 所有 CLI/stub/工作区/浏览器 profile 均在系统临时目录；未触碰真实 appdata。

## 3. 真实 CLI + 临时工作区 + 本地 OpenAI-compatible stub

### 3.1 每次浏览器独立临时环境

- Chrome：CLI origin `http://127.0.0.1:11750`，stub `http://127.0.0.1:11749/v1`。
- Edge：CLI origin `http://127.0.0.1:23838`，stub `http://127.0.0.1:23837/v1`。
- 命令模板（两端相同，参数为各自临时目录）：

```powershell
$env:CHIRON_OPENAI_API_KEY = '<local-stub-api-key>'   # 仅经环境变量传入，未写入报告/日志
$env:CHIRON_OPENAI_MODEL = 'chiron-e2e-tools-model'
$env:CHIRON_OPENAI_BASE_URL = 'http://127.0.0.1:<stub-port>/v1'
rust/target/debug/chiron-cli.exe serve `
  --data-dir <TEMP>\runs\<final-run>\data `
  --bind 127.0.0.1:0 `
  --web-dir D:\desket\compare\chiron\rust\crates\chiron-web\dist `
  --workspace <TEMP>\runs\<final-run>\workspace
```

- 启动日志确认：`serving static chiron-web assets on the gateway origin`；`OpenAI-compatible agent enabled with workspace tools model=chiron-e2e-tools-model ... workspace_tools=true tool_count=3`；`chiron gateway listening local_addr=127.0.0.1:<port> ... agent_enabled=true workspace_tools_enabled=true`。
- health 校验（两次均通过，退出码 0）：

```text
health check passed: http://127.0.0.1:11750/healthz returned HTTP 200 with {"status":"ok"}
health check passed: http://127.0.0.1:23838/healthz returned HTTP 200 with {"status":"ok"}
```

- 上游请求中实际 tools 为 `list_files`（无必填参数）、`read_file`（required `["path"]`）、`write_file`（required `["path","content"]`）；`write_file` 的定义明确声明需审批，且只允许工作区相对路径。完整 schema 见证据 JSON 的 `upstreamToolDefinitions`。

### 3.2 本地 stub（仅临时目录，未入库，收尾已删除）

- Python `ThreadingHTTPServer` 仅绑定 `127.0.0.1:0`；`GET /healthz`、`GET /__state`（测试自用）与 `POST /v1/chat/completions`；无任何外网请求。
- `Authorization` 在进程内与预期 stub key 做常量时间比较，仅记录 `authorization_present` / `authorization_scheme` / `authorization_bearer_ok` 布尔值，不记录 key；请求体、响应 chunk 时间线写入临时日志。
- 依据最后 user 文本中的关键词决定回合，并在第二次请求（messages 含 `role=tool`）返回最终回合：
  - `EDIT_CASE`：`write_file` 原参数 `{"path":"edit.txt","content":"ORIGINAL_CONTENT_FROM_STUB_SHOULD_BE_REPLACED"}`，call id `call_e2e_edit_1`；`EDIT` 后工作区 `edit.txt` 内容变为浏览器编辑内容。
  - `REJECT_CASE`：`write_file` 原参数 `{"path":"reject.txt","content":"THIS_FILE_MUST_NOT_BE_WRITTEN_BY_REJECT_CASE"}`，call id `call_e2e_reject_1`。
  - `APPROVE_CASE`：`write_file` 原参数 `{"path":"approve.txt","content":"APPROVED_CONTENT_WRITTEN_BY_TOOL"}`，call id `call_e2e_approve_1`。
  - `STOP_CASE`：慢流文本回合，1 个 role 块 + 24 个文本块（每块后 450ms，约 10.8s）+ finish/usage/DONE；用于 Stop/cancel。
- 工具回合首轮 SSE：`tool_calls` 头部块（index 0、id、type function、name write_file）→ 3 个 `arguments` 增量块（跨块拼接完整 JSON）→ `finish_reason:"tool_calls"` → usage（120 / 30）→ `data: [DONE]`。
- 收到工具结果后的最终 SSE：3 个 `content` 增量（总长约 620–630 字符，含一段重复 4 次的长无空格中英文串及 `END-OF-TOOL-FINAL-WRAP-CHECK`）→ `finish_reason:"stop"` → usage（180 / 50）→ `data: [DONE]`。最终文本根据工具结果写出「工具已完成…」或（Reject 路径）「工具已拒绝…」。
- 实测上游请求头/请求体字段（两浏览器、各回合一致）：`Content-Type: application/json`、`Accept: text/event-stream`、`User-Agent: chiron-engine/0.1.0`、有效 `Authorization: Bearer …`、`model:"chiron-e2e-tools-model"`、`stream:true`、`stream_options:{"include_usage":true}`；请求体内不含 API key。

## 4. 浏览器自动化与界面取证方式

- 浏览器：Chrome `153.0.8010.53`、Edge `159.0.4402.78`（均 headless，独立临时 `--user-data-dir`，`--remote-debugging-port=0`、`--window-size=1440,900`、DPR 1、禁用扩展/后台网络/翻译等；启动环境过滤掉全部 `CHIRON_*` 变量）。
- 驱动：临时 Node v25.2.1 脚本（无 npm 依赖，原始 WebSocket 连 CDP，未入库，收尾已删除）；真实 `Input.dispatchMouseEvent`（moved/pressed/released）、`Input.insertText`、`Input.dispatchKeyEvent`（Enter/Backspace/Ctrl+A）。
- AppShell 是 canvas：**界面文案与布局状态均由截图目视判断，未做 DOM/AX 文案断言**；DOM 仅用于 canvas 是否出现、隐藏 `<textarea>` 的 `value/selection`、`localStorage/sessionStorage/cookie/URL`、资源 URL 与网络状态。
- 页面 DOM 的 `<textarea>` 是 GPUI Web 的 IME 镜像（真实输入组件）；`Input.insertText` 会先改变该镜像并触发 `input` 事件，再经 GPUI 导入。窗口 `error`/`unhandledrejection`、input/keydown/focus 事件通过 `Page.addScriptToEvaluateOnNewDocument` 只读观测（不修改 UI 状态）。
- 点击坐标按两浏览器实际视口微调（Chrome 1418×802；Edge 1410×805，composer/Stop 坐标随高度/宽度偏移）；其余工具卡按钮坐标保持一致。

## 5. 覆盖的四条浏览器路径

所有回合均在真实页面中：打开 `http://127.0.0.1:<port>/` → 点击侧栏「对话」→ 点击「新会话」→ 点击 composer/输入文本/按 Enter → 等待 SSE/工具事件/会话回合。四个场景各建一个新会话（共 4 个会话、4 条 user 消息、4 次 `POST /turns`）。

### 5.1 公共的上游/回合断言（两浏览器全部通过）

- 每个工具回合两次 `POST /v1/chat/completions`：
  1. 首次请求 `messages` 恰为 `[{"role":"user","content":"<页面输入文本>"}]`（不含 system/历史）；tools 存在且名字恰为 `["list_files","read_file","write_file"]`。
  2. 第二次请求 `messages` 角色序列为 `["user","assistant","tool"]`；assistant 的 `content` 为 `""`，带 1 个 `tool_calls`（id 与首轮相同、type `function`、function.name `write_file`、arguments 为原始 stub 参数）；tool 消息的 `tool_call_id` 与该 id 一致，content 等于工具执行结果（见各场景）。
- 首轮 usage `120/30`，次轮 usage `180/50`；回合累计 **300 输入 / 80 输出**（turn 响应与 DB 的 `turns.input_tokens/output_tokens` 一致）。
- 回合响应 `status:"completed"`，`messages` 共 3 条：assistant(tool_call) 0 字符内容、tool 结果、最终 assistant 文本；最终文本包含预期「工具已完成」/「工具已拒绝」提示与长串末尾 `END-OF-TOOL-FINAL-WRAP-CHECK`。
- 三个审批 `POST /v1/sessions/{id}/approvals/{tool_call_id}` 均 HTTP **200**、`Content-Type: application/json`、`Content-Length: 41`，URL 限定在当前会话下；请求体分别为 `{"decision":"edit","arguments":{"path":"edit.txt","content":"EDITED_BY_BROWSER_TEXTAREA_2026-12-30 | 编辑后的内容"}}`、`{"decision":"reject"}`、`{"decision":"approve"}`。
- **关于审批/取消响应的 `net::ERR_ABORTED`**：wasm 客户端（`chiron-client` 的 `post_json_ignoring_response`）在 2xx 后只看状态、不读取响应体，故 CDP 上这些 Fetch 以 `net::ERR_ABORTED` 收尾；`status=200`、`Content-Length` 与 `dataReceived` 字节数仍可见（审批 41 字节，取消 42 字节）。这与 `/v1/events` 在回合完成后被客户端主动关闭同类，**属于客户端既定行为**，不是产品失败（详见 §6.2 与 §7.2）。

### 5.2 Edit（Chrome 与 Edge 均通过）

- 操作：等待审批 → 点击「编辑」→ 真实 Textarea 自动聚焦 → `Ctrl+A`（DOM `selectionStart=0, selectionEnd=77`）→ `Backspace`（清空为 `""`）→ 逐字符 `Input.insertText` 78 个字符（JSON：`{"path":"edit.txt","content":"EDITED_BY_BROWSER_TEXTAREA_2026-12-30 | 编辑后的内容"}`）→ 点击「应用编辑」。
- 证据：
  - 打开编辑时隐藏 textarea 值 = 77 字符的合法原始 JSON；清空后 `valueLength=0`；逐字符输入后隐藏 textarea 值 = 78 字符目标 JSON，`input` 事件链中最后一次 `valueLength=78`；`应用编辑` 后编辑输入框释放（隐藏 textarea 回到空，`valueLength=0`）。
  - 审批请求体（见上）携带编辑后的完整 `arguments`；工具结果 `{"bytes":58,"path":"edit.txt","replaced":false}`；第二轮 assistant 的 tool_calls 回放仍为 stub 原始参数（见 §7.3）。
  - 工作区实际 `edit.txt` 内容 = `EDITED_BY_BROWSER_TEXTAREA_2026-12-30 | 编辑后的内容`，58 字节，SHA-256 `1c0f6809e6c5a7c407aca1460cda7caecaa14a2ffa5329c92e4eb6a369f676d2`（两浏览器相同）。
  - 最终截图上方可见 **`Token 用量: 300 输入 / 80 输出`**（置于会话标题与转录之间），tool 消息显示编辑后的结果，最终 assistant 以「工具已完成」开头且长无空格串在气泡内换行，末尾完整。
- 截图：`browser-e2e-tools-edit-await.png`（等待审批）、`browser-e2e-tools-edit-edited.png`（编辑中/编辑后 Textarea 完整合法 JSON）、`browser-e2e-tools-edit-submitted.png`（工具调用成功 + 最终回复流式生成中）、`browser-e2e-tools-edit-final.png`（最终完成 + Token 用量）。Edge 已留 `-edge` 版编辑中/最终截图。

![Edit 等待审批](browser-e2e-tools-edit-await.png)

![Edit 编辑后 Textarea](browser-e2e-tools-edit-edited.png)

![Edit 审批提交后工具成功、回复流式生成](browser-e2e-tools-edit-submitted.png)

![Edit 最终完成与 Token 用量](browser-e2e-tools-edit-final.png)

### 5.3 Reject（Chrome 与 Edge 均通过）

- 操作：等待审批 → 点击「拒绝」→ 等待审批 200 → 工具结果/`tool_result` → 最终回复。审批请求 `{"decision":"reject"}`（无 arguments）。
- 断言：
  - 工具结果 `{"error":"Tool 'write_file' denied by user"}`（tool 消息 44 字符），并作为 `role=tool` 回传给 stub 第二轮；turn 仍为 `completed`（工具级错误不把回合标 failed），tokens 300/80。
  - 最终 assistant 文本 630 字符，包含「工具已拒绝：write_file 未获批准，reject.txt 没有写入工作区。」提示；截图显示工具结果消息与最终回复均完整。
  - **工作区不存在 `reject.txt`**（Edit 场景写入的 `edit.txt` 当时仍在）；DB 中该会话 messages 角色 `["user","assistant","tool","assistant"]`，tool 消息内容与 stub 工具结果一致。
  - 截图顶部可见 `Token 用量: 300 输入 / 80 输出`。

![Reject 最终状态](browser-e2e-tools-reject-final.png)

### 5.4 Approve（Chrome 与 Edge 均通过）

- 操作：等待审批 → 点击「批准」→ 审批 200（`{"decision":"approve"}`）→ 工具结果 → 最终回复。
- 断言：
  - 工具结果 `{"bytes":32,"path":"approve.txt","replaced":false}`；工作区 `approve.txt` 实际内容 = `APPROVED_CONTENT_WRITTEN_BY_TOOL`，32 字节，SHA-256 `88c73e3c4d72eb69298e3c5422a959e160bb6a0cf894e2ad5ca22dba20d3e9de`。
  - 最终 assistant 文本 626 字符，包含「工具已完成」；turn tokens 300/80；截图显示工具结果消息、最终回复与 `Token 用量: 300 输入 / 80 输出`。
  - DB messages 角色 `["user","assistant","tool","assistant"]`，turns `completed` 300/80，run_events 含 `tool_call/approval/tool_result/done`。

![Approve 最终状态](browser-e2e-tools-approve-final.png)

### 5.5 Stop / Cancel（Chrome 与 Edge 均通过）

- 操作：发送 `STOP_CASE` 文本（慢流回合）→ 等 stub 已发出至少 3 个慢流文本块（截图可见分片 01/24–03/24）→ 点击「停止」→ 等待 `POST /v1/sessions/{id}/cancel` 200 → `turns` 以 `cancelled` 收尾。
- 断言：
  - cancel 请求体为 `{}`，响应 HTTP **200**、JSON、`Content-Length: 42`、`dataReceived` 42 字节（客户端按设计不读 body，CDP 收尾为 `ERR_ABORTED`）；turns 响应 `status:"cancelled"`、`input_tokens:0`、`output_tokens:0`、`messages:[]`（部分 assistant 文本不落库）。
  - stub 慢流记录 `completed=false`、`aborted_by_client=true`（上游连接在约 7 个 chunk 后被取消中断，未跑完 24 块）；第二轮上游请求不存在。
  - 最终截图显示 **`Token 用量: 0 输入 / 0 输出`**、用户消息保留、`回复已取消` 错误与「重试回复」按钮，无最终 assistant 气泡；composer 回到可用「发送」态，停止按钮消失。
  - DB 该会话 messages 仅 `["user"]`；turns 唯一记录 `cancelled`、0/0；run_events 为 `text×4`（取消前流出的分片）+ `cancelled`，无 tool 事件。
  - 未捕获到「停止中…」按钮瞬态截图（取消完成很快，`stop-requested` 与 `stop-final` 帧相同）；流式运行中与取消后终态已覆盖。

![Stop 流式运行中（慢流分片与停止按钮）](browser-e2e-tools-stop-streaming.png)

![Stop 取消后最终状态](browser-e2e-tools-stop-final.png)

## 6. 网络、console、存储与数据库对账

### 6.1 浏览器网络（Chrome、Edge 各 33 个请求；状态码只有 200/201）

| 请求（方法 + 路径类型） | 次数 | 状态/结果 |
| --- | ---: | --- |
| `GET /`、`/chiron_web.js`、`/chiron_web_bg.wasm` | 3 | 均 200（正式 release 资源） |
| `POST /v1/auth/session` | 1 | 200，无 Authorization |
| `GET /v1/sessions?limit=100&offset=0` | 5 | 均 200 |
| `POST /v1/sessions` | 4 | 均 201 |
| `GET /v1/sessions/{id}/messages` | 4 | 均 200 |
| `POST /v1/sessions/{id}/messages` | 4 | 均 201（请求体 `content` 与页面输入一致） |
| `GET /v1/events?session_id={id}` | 4 | 均 200 `text/event-stream`，收尾为 200 后 `ERR_ABORTED` |
| `POST /v1/sessions/{id}/turns` | 4 | 均 200 `application/json`，`status=completed` ×3、`cancelled` ×1 |
| `POST /v1/sessions/{id}/approvals/{tool_call_id}` | 3 | 均 200、JSON、Content-Length 41，收尾 `ERR_ABORTED`（客户端不读 body） |
| `POST /v1/sessions/{id}/cancel` | 1 | 200、JSON、Content-Length 42，收尾 `ERR_ABORTED`（客户端不读 body） |
| 合计 | **33** | 25×200、8×201；**0 个 404、0 个其他 4xx/5xx** |

- 29 个受保护 `/v1` 请求（除 bootstrap）全部带 `Authorization: Bearer <同一 token>`；token 指纹（SHA-256 前缀）Chrome `76041509c12c7be9`、Edge `557b8c5e6006cf3f`；每个浏览器内指纹数 = 1。bootstrap 请求无 Authorization。
- `/v1/events` 4 次 CDP `dataReceived` 字节数（Chrome/Edge 相同）：`2431`、`2451`、`2429`、`974`（对应 Edit、Reject、Approve、Stop 回合；Stop 少，因为取消前只流出 4 个分片）。每个事件流 `dataEvents` 为 6–7（Stop 为 6），回合完成/取消后 0–4ms 由 UI 关闭。
- 审批/取消的响应体虽未在浏览器读取，但 `POST /approvals` 的 `Content-Length:41` 与批准/拒绝/编辑三种请求均被 CLI 接受并继续执行（工具结果、文件、DB、最终回复全部印证）；CLI 日志显示对应路径 `status=200`。

### 6.2 console / 异常 / 网络失败

| 检查项 | Chrome | Edge |
| --- | --- | --- |
| `Runtime.consoleAPICalled` | 9（4 info + 5 warning，均为已知 WebGPU 初始化和 mono 字体缺失） | 9（同构） |
| `console.error` | **0** | **0** |
| `Runtime.exceptionThrown` | **0** | **0** |
| 页面钩子 `error` / `unhandledrejection` | **0 / 0** | **0 / 0** |
| `Log.entryAdded` | 1 条 warning（`powerPreference` 在 Windows 被忽略），0 error | 同左 |
| HTTP 404 / 其他 4xx/5xx | **0 / 0** | **0 / 0** |
| 网络 `loadingFailed` 总数 | 8，全部为预期的 200 后客户端主动取消 | 8（同） |
| 非预期 loading failure | **0** | **0** |

- 8 个预期 abort = 4 个 `/v1/events` + 3 个 `/v1/approvals/*` + 1 个 `/v1/cancel`；条件均为 `status=200`、`canceled=true`、`net::ERR_ABORTED`。排除这些后 `abnormalLoadingFailures=[]`。
- 5 条 font warning（DejaVu Sans Mono 等）与 1 条 `powerPreference` warning 与上一轮 smoke 相同，非本轮新增。

### 6.3 Token / storage 安全

- 在 6 个时点（home、Edit await/final、Reject final、Approve final、Stop final/final）对 `localStorage`、`sessionStorage`、`document.cookie`、URL 与 resource URL 扫描：两浏览器所有时点 `localStorage/sessionStorage keys=[]`、cookie 长度 0、URL 仅 origin；真实网关 token 与 stub API key 均未出现在存储、cookie、URL 或资源 URL 中；`storageAuditAllClean=true`。
- 浏览器子进程启动环境已过滤全部 `CHIRON_*`；CLI stdout/stderr、stub stdout、`browser-e2e-tools-smoke.json` 均不含 stub API key；结果 JSON 不含网关 token（`resultJsonContainsStubKey=false`、`resultJsonContainsGatewayToken=false`、`cliLogsContainStubKey=false`）。仅保存 token 的 SHA-256 前缀指纹。

### 6.4 SQLite 对账（两浏览器最终 DB 均通过）

- `PRAGMA integrity_check` = `ok`；`user_version=4`；4 个会话。DB 路径为临时 run 目录下 `data/chiron.db`。
- 各场景 DB 与 API/工作区对账结果：

| 场景 | DB messages 角色（seq 序） | turns | run_events kinds（按写入顺序） |
| --- | --- | --- | --- |
| Edit | `user, assistant(工具调用), tool, assistant(最终)` | `completed`, 300/80 | `usage, tool_call, approval, tool_result, text×3, usage, done` |
| Reject | `user, assistant, tool, assistant` | `completed`, 300/80 | 同上 |
| Approve | `user, assistant, tool, assistant` | `completed`, 300/80 | 同上 |
| Stop | `user` | `cancelled`, 0/0 | `text×4, cancelled` |

- DB 中 tool 消息内容与 stub 收到的最终工具结果一致（Edit：`{"bytes":58,"path":"edit.txt","replaced":false}`；Reject：`{"error":"Tool 'write_file' denied by user"}`；Approve：`{"bytes":32,"path":"approve.txt","replaced":false}`）；DB 中最终 assistant 内容与 `/turns` 响应中的最终消息逐字符相等。
- 最终工作区仅含 `edit.txt`（58 B，内容见 §5.2）与 `approve.txt`（32 B，内容见 §5.4）；`reject.txt` 不存在；Stop 未产生文件。

## 7. 发现、根因与处理

### 7.1 真实浏览器 Textarea 一次性整段替换丢前缀（上游依赖缺陷，范围外，未修）

- 触发：在真实 Textarea（编辑工具参数）内 `Ctrl+A` 后，用**一次** `Input.insertText` 把 77 字符的原始 JSON 整段替换为共享相同前缀 `{"path":"edit.txt","content":"` 和目标后缀 `"}` 的 78 字符 JSON。
- 实际：
  - 隐藏 DOM textarea 的 `activeElement.value` = 完整合法 78 字符 JSON（`selectionStart=0, selectionEnd=77` 的 Ctrl+A 已生效，input 事件也已触发）。
  - 但 canvas 上 GPUI Textarea 显示为 `EDITED_BY_BROWSER_TEXTAREA_2026-12-30 | 编辑后的内容"}`（**丢了公共前缀**）；点击「应用编辑」后 UI 显示红色错误 `参数不是合法的 JSON`（见 `browser-e2e-tools-edit-json-error.png`），且**没有**发出 `POST /approvals`（该次探索运行中审批请求数为 0，`/turns` 保持 pending）。
- 根因线索：crates.io 依赖 `gpui-platform_web 0.3.0`（`events.rs` 的 `register_input`）把隐藏 textarea 的输入按 `old_value/new_value` 公共前缀/后缀 diff 导入 GPUI 编辑态；后缀被 post-edit caret 锚定为 0，`inserted_text` 被剥掉公共前缀，而替换范围是 app 的整段选择，故整段替换共享前缀时 GPUI 草稿丢前缀。问题在第三方依赖的输入镜像逻辑，不在本轮允许修改的 `chiron-ui`/`chiron-cli`/`chiron-web`/engine workspace 范围内。
- 处理：**未改源码**（根因范围外；按任务要求保留证据与阻断点）；最终 E2E 的 Edit 使用正常用户也可行的替代输入序列：`Ctrl+A → Backspace 清空 → 逐字符输入替换 JSON`，随后「应用编辑」、审批、工具结果、最终回复与工作区内容全部通过。该缺陷仍会影响真实用户「全选后一次粘贴/替换整段 JSON」的编辑方式，建议后续升级/修补 `gpui-platform_web` 或在允许的依赖范围内修复并回归。

![上游输入缺陷复现：应用编辑提示参数不是合法的 JSON](browser-e2e-tools-edit-json-error.png)

### 7.2 预期 abort 不是产品 bug

- `POST /approvals` 与 `POST /cancel` 的 2xx 响应由 wasm 客户端 `post_json_ignoring_response` 有意不读 body，Chrome/Edge 因此将对应 Fetch 记为 `net::ERR_ABORTED`；`/v1/events` 则在回合终态后由 UI 主动 drop。三者在 CDP 中都是 `status=200`、`canceled=true`。外部自动化若要求所有 `loadingFailed=0`，需把这三类 200 后客户端取消排除；本任务按此口径得到 `abnormalLoadingFailures=[]`。

### 7.3 其他观察

- **Edit 后回放给模型的 assistant tool_calls 仍是原始参数**：第二轮上游请求中 assistant.tool_calls 的 arguments 是 stub 原始 JSON，而 tool 消息与工作区内容是编辑后参数执行的结果（bytes 58 而非原始内容的 45）。本轮 turn 的 UI/文件/DB 均正确；但后续同一会话继续对话时，模型将看到「原始调用参数 + 基于编辑后参数的工具结果」的不一致回放。根因位于 `chiron-engine` runtime 的工具循环（不在本轮允许的 workspace 工具模块范围，未改）；建议后续评估是否用编辑后参数更新回放历史。
- 临时校验用 stub 的 `scenario_from_text` 最初未把 `STOP_CASE` 标成独立 scenario，导致首轮等待超时；修正的是临时 stub，不是产品代码。
- 临时驱动在探索中曾点击 composer 白色输入区中心（800,630）未使 GPUI 取得输入焦点（随后改用本轮及上一轮已验证的 composer 区域坐标 780,666 / Edge 776,669 后正常）；未进一步定性，未作为产品缺陷上报。
- 最终界面截图由 canvas 目视读取：Edit/Reject/Approve 完成态顶部均显示 `Token 用量: 300 输入 / 80 输出`；Stop 完成态显示 `Token 用量: 0 输入 / 0 输出` 与 `回复已取消`。

## 8. 测试与静态校验

均在 `rust/` 下执行（本报告最终写入前），全部退出码 0；本轮无源码改动。

| 命令 | 结果 | 墙钟 |
| --- | --- | ---: |
| `cargo fmt -p chiron-web -p chiron-cli -p chiron-engine -p chiron-ui -- --check` | 通过 | 0.36s |
| `cargo test -p chiron-web` | **10 passed**，0 failed；doc tests 0 | 12.19s |
| `cargo test -p chiron-cli` | 单元 **23** + `tests/cli.rs` **6** + `tests/serve.rs` **12**，共 **41 passed**，0 failed；doc tests 0 | 8.69s |
| `cargo test -p chiron-engine workspace::` | **14 passed**，0 failed（其余测试按过滤未跑） | 0.71s |
| `cargo test -p chiron-ui` | **136 passed**，0 failed；doc tests 0 | 1.17s |
| `cargo clippy -p chiron-web --all-targets -- -D warnings` | 通过，无 warning | 1.29s |
| `cargo clippy -p chiron-web --target wasm32-unknown-unknown --all-targets -- -D warnings` | 通过，无 warning | 2.79s |
| `cargo clippy -p chiron-cli --all-targets -- -D warnings` | 通过，无 warning | 10.11s |
| `cargo clippy -p chiron-engine --all-targets -- -D warnings` | 通过，无 warning | 10.03s |
| `cargo check -p chiron-web --target wasm32-unknown-unknown` | 通过 | 1.31s |

- `chiron-cli` 的 `tests/serve.rs` 包含原生 `cli_workspace_tools_run_tool_call_approval_write_and_final_reply`（真实 HTTP + 本地 stub，覆盖 workspace 工具/审批/落库/最终回复），本轮通过。
- 未运行全 workspace `cargo test` / `cargo clippy --workspace`（范围外文件正被其他 agent 并行修改，且本轮无源码改动）；`cargo fmt --all` 未运行。

## 9. 清理状态与未验证风险

### 9.1 清理

- 两轮正式运行的浏览器均由 CDP `Browser.close` 正常关闭：`browserExitCode=0`、`browserClosedByUs=true`、`profileRemoved=true`、`profileStillExists=false`；CLI 与 stub 进程由驱动停止；临时 run 目录（含 data/workspace/logs/shots/profile）、临时 stub、CDP 脚本、校验脚本收尾时删除。
- `rust/crates/chiron-web/dist/` 保持 ignored，未入库；临时脚本/截图原始时间线/数据库临时文件均未入库。`reports/browser-e2e-tools-*` 是本任务唯一新增文件（另有本报告）。

### 9.2 未验证 / 残留风险

- **上游输入缺陷未修复**（§7.1）：浏览器中全选后一次性替换/粘贴整段共享前缀的 JSON 仍会触发「参数不是合法的 JSON」；最终 E2E 的 Edit 使用清空后逐字符输入的方式通过。后续修复依赖 `gpui-platform_web` 或在允许范围内调整输入接入。
- **Edit 回放参数不一致**（§7.3）：后续同一会话的模型上下文可能看到原始 tool_calls 参数与编辑后工具结果不匹配；本轮未做同会话第二轮追问验证。
- 只验证了单次 `write_file` 工具调用（approve/reject/edit）；未在浏览器验证 `list_files`/`read_file`、多工具并行、未知工具、参数非法、审批提交失败重试、审批超时/断线、取消发生在审批等待阶段、停止中瞬态文案、重复点击/防重入。
- 未验证刷新/重启 CLI 后从 SQLite 重新加载消息、同一会话多回合、滚动历史、Markdown/附件等；未验证真实外部 LLM/TLS/重试/超时、代理、SSRF。
- CDP 仍无法抓取客户端主动中止后的完整 SSE/审批 body；当前证据为浏览器 `Network` 状态/字节计数 + stub 上游 chunk/请求日志 + 截图层内容/用量文字 + `/turns` 响应 + SQLite 直读的组合。
- 只测 Windows headless Chrome 153 / Edge 159（WebGPU 成功路径）；未测 Firefox/Safari/WebKit、macOS/Linux、真实桌面窗口、GPU 驱动差异、WebGL2 fallback、IME 组合输入（使用 `Input.insertText` 而非真实 IME composition）、移动端/触摸、RTL、高 DPI/缩放、窗口 resize、窄视口。
- 构建为热缓存增量 release 构建（4.39s，cargo 0.72s），不是冷构建；未启用 wasm-opt/LTO/strip。
- 范围外其他 agent 并发修改（`.gitignore`、`frontend-vue/src/views/SkillsView.vue`）未由本任务验证；本任务范围哈希在验证期间保持一致。

## 10. 证据文件（本轮新增，均在 `reports/`，未提交）

| 文件 | 字节 | SHA-256 | 说明 |
| --- | ---: | --- | --- |
| `browser-e2e-tools-smoke.md` | 本报告 | — | 总结、步骤、断言、根因与未验证项 |
| `browser-e2e-tools-smoke.json` | 374,456 | `a89591ee2629f58bed15f5fe35f679482e5b4072595e93b4bf68b682037f0a3a` | Chrome + Edge 合并精简证据 JSON：全部 checks、每场景上游请求/工具结果/最终回复、网络请求、DB、清理与上游缺陷记录；不含 token/API key |
| `browser-e2e-tools-edit-await.png` | 68,162 | `e9a648709c89c7ae8776ebf6c6efa2ffce9e0999b5982eda69eff237c41fe587` | Chrome Edit 等待审批：工具卡、参数、批准/拒绝/编辑按钮、停止按钮 |
| `browser-e2e-tools-edit-edited.png` | 77,947 | `93235afede86869b3037280199fff7b810e9fd58f8099f060d7c98443e75fa7a` | Chrome Edit 编辑后真实 Textarea 内完整合法 JSON、应用/取消编辑按钮 |
| `browser-e2e-tools-edit-submitted.png` | 95,417 | `12175f088ff337d2a822ba520f64c9735d59e564aceabeadae55ee5e0c01c9c5` | Chrome 应用编辑后：审批已提交、工具调用成功、最终回复流式生成 |
| `browser-e2e-tools-edit-final.png` | 137,844 | `d96dec2b811adf6494e142ab2be8aa7aa6e0ff8abc55575fa557d7009dc04fb8` | Chrome Edit 最终：Token 用量 300 输入/80 输出、结果消息与最终回复长文本换行 |
| `browser-e2e-tools-reject-final.png` | 140,266 | `3ab23b085878722445c174f8f46a4c12d026f10e2ab9cd3236ee14289dfa91d6` | Chrome Reject 最终：拒绝错误工具结果、最终回复、Token 用量 300/80 |
| `browser-e2e-tools-approve-final.png` | 146,270 | `5e42325206b2009ef25fb10b19aafb3eb67a2b792d3b2b40843eca8656b59c77` | Chrome Approve 最终：批准写入结果、最终回复、Token 用量 300/80 |
| `browser-e2e-tools-stop-streaming.png` | 83,747 | `e59cf06f32a8546b9c43bc71e79a4b4ae1fde95809dbf2cad799652d61ec521c` | Chrome 慢流流式运行中：分片 01/24–03/24、停止按钮 |
| `browser-e2e-tools-stop-final.png` | 68,018 | `0f2dddecdcadbb0fe90b4c9a144dee87160cd295ce7e9e1b12f43f78034a23f0` | Chrome Stop 取消后：Token 用量 0 输入/0 输出、回复已取消、重试回复 |
| `browser-e2e-tools-edit-edited-edge.png` | 78,070 | `124fbca414668061eae71aeea58a1d0164c0d57d9de48c14d45aa7fb1120c960` | Edge Edit 编辑后的完整合法 JSON |
| `browser-e2e-tools-edit-final-edge.png` | 138,584 | `f0d1ecd5d46653c1a62da20599aaeb10298304049f51209a3326572d42e05105` | Edge Edit 最终：Token 用量 300/80 与最终回复 |
| `browser-e2e-tools-reject-final-edge.png` | 140,067 | `9ed6c346a75f14e068fc22041164a464e5e4eff0d215976b408f001a7b8c1311` | Edge Reject 最终 |
| `browser-e2e-tools-stop-streaming-edge.png` | 83,940 | `685880f1c8da069384ec034b21cdce0196f2c04d2ee0cf39d29f125f2ae0336d` | Edge 慢流流式运行中 |
| `browser-e2e-tools-stop-final-edge.png` | 68,217 | `d6a5e70b0694c0406b05bd85f5c6469a4e8b51938b0c7b7e84b81de5ffdfe7c6` | Edge Stop 取消后（0/0、回复已取消） |
| `browser-e2e-tools-edit-json-error.png` | 77,817 | `dc115702ed674cbec2aed5561237ad1a617f90815d81d97f97b4609e2226d753` | 上游输入缺陷复现：一次性整段替换丢前缀，应用编辑提示「参数不是合法的 JSON」 |

- 临时 run 目录与原始日志在收尾时删除；完整请求/断言/数据库字段已汇总进 `browser-e2e-tools-smoke.json`。截图来自最终 `final-chrome-2026-12-29T23-49-32-632Z` / `final-edge-2026-12-29T23-50-21-627Z` 运行；缺陷截图来自探索运行 `full-chrome-dev2-2026-12-29T23-43-57-139Z` 的 `debug-edit-no-approval.png`（未改内容）。
