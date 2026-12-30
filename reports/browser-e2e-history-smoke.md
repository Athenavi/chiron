# 真实浏览器 E2E：持久化历史工具调用回放修复验收（Chrome 153 / Edge 159）

- 日期：2026-12-30（Asia/Shanghai）；正式运行时段 UTC `2026-12-30T02:15:12.884Z–02:16:06.765Z`（Chrome）与 `2026-12-30T02:16:28.155Z–02:16:59.143Z`（Edge）。
- 基线：分支 `gpui-kit`，HEAD `c5643ef94928442e7db7f5466790cc6607da39e935fa22e77d340ec140a8047f`。开始时工作树已有未提交的功能改动：`rust/crates/chiron-gateway`、`chiron-client`、`chiron-ui`（历史工具调用投影 / 客户端 DTO / Chat 历史只读卡，i18n key 106→107），属于待验收代码，未回退。
- 允许范围：只新增 `reports/browser-e2e-history-*` 证据；**本任务未修改任何产品源码、docs 或 Cargo 文件**，未 commit/checkout/stash。临时 stub、驱动、日志、DB 副本全部在 `%TEMP%`，收尾时删除。
- **结论：通过。** 用当前工作树重建的 release wasm + 真实 `chiron-cli serve` + 本地 loopback OpenAI-compatible SSE stub + headless 浏览器原始 CDP 测试：
  1. **Chrome 153 完整通过 READ / WRITE / EDIT 三场景**：READ 首轮生成期间显示两张临时工具卡且无审批按钮；completed 与 `Page.reload` 后均显示两张只读历史卡（`list_files`、`read_file`；工具名、参数、结果、成功状态齐全），**不再出现空“助手”气泡或独立重复的“工具结果”气泡**；WRITE 批准后与刷新后显示唯一 `write_file` 只读历史卡，**卡片上无批准/拒绝/编辑按钮**；EDIT 的真实 Textarea 编辑输入生效，完成后与刷新后历史卡参数为**编辑后的参数**。
  2. **Edge 159 完整通过 READ 完成 + `Page.reload` 后历史卡恢复**；与 Chrome 的画面、API、DB 结果一致。
  3. Chrome **116/116**、Edge **64/64** 项自动化检查通过（`overallPassed=true`，`fatalError=null`），0 个 HTTP 4xx/5xx、0 个 `console.error`、0 个未捕获异常/窗口错误/未处理 rejection、0 个非预期 loading failure；只读 SQLite 核对与 API 投影、工作区文件完全一致，证据中无真实密钥/token 原文。

| 浏览器 | 版本 | 视口 / DPR | 场景与自动化检查 | 网络请求 | console.error / 异常 / 异常 loading failure | 总计 |
| --- | --- | --- | --- | ---: | --- | ---: |
| Chrome | 153.0.8010.53 | 1418×802 / 1 | READ 20/20、WRITE 20/20、EDIT 24/24；global 30/30、DB 18/18、cleanup 4/4 | 43（37×200 + 6×201） | 0 / 0 / 0 | **116/116** |
| Edge | 159.0.4402.78 | 1418×802 / 1 | READ 20/20；global 30/30、DB 10/10、cleanup 4/4 | 17（15×200 + 2×201） | 0 / 0 / 0 | **64/64** |

> 每个浏览器的 READ/WRITE/EDIT 均在**独立新会话**中执行；配合 network `GET /v1/sessions/{id}/messages` 与 `POST .../turns` 响应、截图、SQLite 只读核对确认「POST /approvals」只在需要审批的 WRITE/EDIT 中各出现 1 次（200），READ 场景为 0 次。

## 1. 源码范围与完整性

- 开始时 `git status --short --branch` 只显示分支行 + 16 个已有产品改动文件（gateway 9、client 5、ui 4；见下）。本任务没有改动其中任何文件，没有新增业务代码。
- 构建前（09:53Z 前）与全部验证/证据收尾后的聚合 SHA-256 完全一致（口径：排除 `dist/`/`target/`，按相对路径排序，把 `"<文件 SHA-256>  <相对路径>"` 行以 LF 连接后取 SHA-256）：

| 范围 | 文件数 | 构建前 = 最终 SHA-256 |
| --- | ---: | --- |
| `rust/crates/chiron-gateway` | 18 | `3a66b9ea0edbe22778ce65235b498e476f727e864b3a7cfb28b67f06f14c2cf1` |
| `rust/crates/chiron-client` | 17 | `f93f87b8ca58f2a6b09021966109f8c0f1fa79b049f137e1f1cff77631bff5b9` |
| `rust/crates/chiron-ui` | 7 | `5f83e094be4dcb72f7b8703eca80d0d9693980f982f726edb3a604263ec14995` |
| `rust/Cargo.lock` | 1 | `dd6b37439831a1455af9cc734b954dcc99d0ae4ac4524d95939b3c8087419f1a` |
| `rust/crates/chiron-web/scripts/build-wasm.ps1` | 1 | `dddcb3f2afeaf63278ceac9cc7aa76c1fcb91918029b24d4c850f8ec69ed1c0b` |

- 验证期间另一个 agent 并发修改了 `docs/overhand.md`（开始时尚干净，非本任务触碰）；本任务在库的唯一新增为 `reports/browser-e2e-history-*`（未跟踪）。`rust/crates/chiron-web/dist/` 保持被忽略（未入库）。
- 本任务未跑 cargo test/clippy（实现 agent 已跑目标单测/clippy）；只重建了 release wasm、debug CLI 并做真实浏览器 E2E。

## 2. Release wasm 构建与 CLI

### 2.1 `chiron-web` release dist

```powershell
# 仓库根 D:\desket\compare\chiron
powershell.exe -NoProfile -ExecutionPolicy Bypass -File rust/crates/chiron-web/scripts/build-wasm.ps1 -BuildProfile release
```

- 退出码 **0**；外层墙钟 **78.16s**；cargo 输出 ``Finished `release` profile [optimized] target(s) in 58.69s``，随后 wasm-bindgen 0.2.130 与页面复制完成，末尾 `[chiron-web] done, output directory: ...\dist`。这是**带已有依赖/编译缓存的增量 release 构建**（chiron-client/ui/web 的 release 重编译），不是冷构建；未启用 wasm-opt/LTO/strip。
- 相对上一轮 `reports/browser-e2e-persistence-smoke.md` 的 release wasm（25,301,203 B），本次增大 **42,566 B**，JS 与 wasm 哈希均变化，反映本次待验收 UI/client 代码并入了新构建。

| `dist/` 文件 | 字节 | MiB | SHA-256 |
| --- | ---: | ---: | --- |
| `chiron_web_bg.wasm` | 25,343,769 | 24.1697 | `6a9dc23df82e02b36ecdf0c4381fbe64d27c8214d949d193eca56c912678313a` |
| `chiron_web.js` | 176,091 | 0.1679 | `fe04b38a8e577581617a4f558523ce40d7dd7982e4fa594fcbd660d4d51aac34` |
| `index.html` | 3,988 | 0.0038 | `eb72efda4a15c7eee3d585c1b61d65d7f42b27e843a1cd1690e0994537a757c8` |
| **合计** | **25,523,848** | **24.3415** | |

- cargo 原始产物 `rust/target/wasm32-unknown-unknown/release/chiron_web.wasm`：27,137,506 B，SHA-256 `8a9cee111b788ff8157db66bd1e22fe87df58fa1bdd0efbde36b073a233d48ea`。
- 浏览器网络证据中每次 `GET /chiron_web_bg.wasm` 的 HTTP `Content-Length` 均为 **25,343,769**，`GET /chiron_web.js` 为 **176,091**，`GET /` 为 **3,988**，证明 Chrome/Edge 实际加载的是本次重建的 dist（而不是旧缓存）。

### 2.2 CLI

- `cargo build --manifest-path rust/Cargo.toml -p chiron-cli` 退出码 **0**，墙钟 **39.56s**（cargo 38.90s）；产物 `rust/target/debug/chiron-cli.exe`：**16,200,192 B**，SHA-256 `36019241e49ef90bea00293fbbe4165112fb95220b1d4f86f4ab1292ebf2b804`；`--version` → `chiron-cli 0.1.0`。浏览器验证使用该 **debug 二进制**（由当前工作树构建，包含待验收 gateway/client/ui 改动），不是 release CLI。
- 两个浏览器分别启动**独立 CLI 实例**（独立临时 data / workspace / profile）：

| 浏览器 | CLI origin | health（真实 `chiron-cli health --url ...`） | 启动日志关键事实 |
| --- | --- | --- | --- |
| Chrome | `http://127.0.0.1:44891` | exit 0；`health check passed: http://127.0.0.1:44891/healthz returned HTTP 200 with {"status":"ok"}` | static chiron-web assets；`workspace_tools=true tool_count=3`；`agent_enabled=true workspace_tools_enabled=true` |
| Edge | `http://127.0.0.1:9261` | exit 0；`health check passed: http://127.0.0.1:9261/healthz returned HTTP 200 with {"status":"ok"}` | static chiron-web assets；`workspace_tools=true tool_count=3`；`agent_enabled=true workspace_tools_enabled=true` |

启动模板（两浏览器各自临时目录；API key 仅经环境变量传入，不写入报告/日志）：

```powershell
$env:CHIRON_OPENAI_API_KEY = '<每次运行随机生成本地 dummy key>'
$env:CHIRON_OPENAI_MODEL = 'chiron-history-e2e-model'
$env:CHIRON_OPENAI_BASE_URL = 'http://127.0.0.1:<stub-port>/v1'
rust/target/debug/chiron-cli.exe serve `
  --data-dir <TEMP>\runs\<run>\data `
  --bind 127.0.0.1:0 `
  --web-dir D:\desket\compare\chiron\rust\crates\chiron-web\dist `
  --workspace <TEMP>\runs\<run>\workspace
```

## 3. 方法

### 3.1 临时环境与 loopback OpenAI-compatible stub

- 每个浏览器 run 独立临时目录：`%TEMP%\chiron-browser-e2e-history\runs\<browser>-<tag>-<UTC时间>\` 下 `data/workspace/profile/logs/shots/dbcheck`；不触碰真实 appdata/工作区。预置工作区文件：`alpha.txt`（23 B，`CHIRON_ALPHA_SEED_FILE\n`）与 `notes/read-target.txt`（95 B，含 `CHIRON_READ_TARGET_7f3a9c2e 只读工具预置文件` / `第二行：READ_ONLY_FILE_CONTENT_MARKER`）。
- 本地 stub 是临时 Node v25.2.1 驱动进程内的 `http.createServer`，仅绑定 `127.0.0.1:0`，提供 `POST /v1/chat/completions`（SSE，`text/event-stream; charset=utf-8`、`Cache-Control: no-cache, no-transform`、`Connection: close`）、`GET /healthz`、`GET /__state`；无外网请求。`Authorization` 只在内存与预期 dummy key 比较，证据只记录存在/方案/是否匹配三个布尔值；请求体记录 `requestBodyContainsApiKey=false`。stub 同时记录上游 `messages` 角色、`tool_calls`、`tool_call_id`、tool 定义名（`list_files`/`read_file`/`write_file`）与 usage。
- stub 在各场景行为：
  - **READ**：首轮一次 assistant SSE 消息返回**同一条 assistant 消息的 2 个 tool_calls**（真实 OpenAI 流式分片：头部块含 `index/id/type/function.name`，随后 arguments 增量）：`call_read_list_1` → `list_files` `{"path":".","depth":2}`；`call_read_file_1` → `read_file` `{"path":"notes/read-target.txt"}`；`finish_reason:"tool_calls"`，usage 120/30，`[DONE]`。第二轮（messages 末尾含两个 `role=tool`）先等待 **3500 ms** 再分 3 段返回文本、`finish_reason:"stop"`、usage 180/50、`[DONE]`。
  - **WRITE**：首轮 `write_file` tool_call（`call_write_1`，参数 `{"path":"history-approved.txt","content":"APPROVED_HISTORY_WRITE_CONTENT_2026-12-30"}`，需审批）；批准后第二轮返回最终文本与 usage 180/50。
  - **EDIT**（可选、本次 Chrome 已测）：首轮 `write_file` tool_call（`call_edit_1`，原始参数含 `ORIGINAL_EDIT_CONTENT_BEFORE_APPROVAL`）；浏览器在真实 Textarea 中改为 `EDITED_BY_HISTORY_E2E_2026-12-30` 并提交编辑；第二轮返回最终文本与 usage 180/50。
  - 三个场景首轮/次轮 usage 均合计 **300 输入 / 80 输出**。
- 本轮最终证据**不包含**可选 followup 场景（见 §6.2 调试说明）。

### 3.2 真实 CLI 与数据库只读核对

- CLI 启动后解析 stdout 的 `local_addr=127.0.0.1:<port>`（`--bind 127.0.0.1:0`），执行真实 `chiron-cli health --url ...`，以同一 origin 打开页面（静态资源与 API 同源）。
- CLI 停止（驱动 `SIGTERM` 终止，Windows 上 exitCode=null、signalCode=SIGTERM）且浏览器/responses 收尾后，把 `data/chiron.db` 连同 `-wal`/`-shm` 复制到临时 `dbcheck/`，由 Python `sqlite3` 以 `file:...?mode=ro` + `PRAGMA query_only=ON` 打开副本查询；业务库从未被查询连接写入。最终证据 `db.openMode="read-only"`、`integrity_check=["ok"]`、`user_version=4`。

### 3.3 浏览器、原始 CDP 与真实输入

- Chrome `153.0.8010.53`（`C:\Users\athenavi\AppData\Local\Google\Chrome\Application\chrome.exe`）与 Edge `159.0.4402.78`（`C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe`），均 headless、独立临时 `--user-data-dir`、`--remote-debugging-port=0`、`--window-size=1440,900`、禁用扩展/后台网络/翻译；浏览器进程环境过滤全部 `CHIRON_*`。
- 临时 Node v25.2.1 驱动（无 npm 依赖，原始 WebSocket 直连 CDP；收尾已删除）。`Emulation.setDeviceMetricsOverride` 固定 **1418×802、DPR 1**；证据 `viewport.observed` 确认 `innerWidth=1418, innerHeight=802, dpr=1, canvas 1418×802`。`Browser.getVersion` 得 `Chrome/153.0.8010.53` / `Edg/159.0.4402.78`。
- 真实输入：`Input.dispatchMouseEvent` 点击 canvas UI 的侧栏「对话」、`新会话`、composer、批准/编辑/应用编辑；点击 composer 后隐藏 `<textarea>`（GPUI Web 的真实 IME 镜像）获得焦点；每条用户消息用 **`Input.insertText`** 注入，证据中 `inbound textarea.value === userText`、`beforeinput/input` 事件 1 次且 value 一致；`Input.dispatchKeyEvent` Enter 发送。
- EDIT 输入序列：点击「编辑」后等待隐藏 textarea 聚焦且值 === 原始参数 JSON → `Ctrl+A`（含 `commands:['selectAll']`，证据 selection 0..len）→ `Backspace`（值清空）→ **逐字符 `Input.insertText`** 完整写入编辑后 JSON → 点击「应用编辑」。
- 刷新为真实 `Page.reload {ignoreCache:true}`；每次刷新后等待新的 `POST /v1/auth/session` 200、`GET /v1/sessions` 200、`GET /v1/sessions/{当前会话}/messages` 200、新文档 probe 的 `installedAt` 更新，再点击「对话」并截图。
- 截图用 `Page.captureScreenshot` 原始 PNG（1418×802）。**AppShell 是 canvas**：卡片是否存在、状态文字、参数/结果摘要、是否出现空“助手”/独立“工具”气泡、是否有批准/拒绝/编辑按钮、Token 用量行、布局是否裁切，均由**逐张截图目视**判断并写入 JSON `manualVisualReview`；DOM 只用于 canvas/隐藏 textarea/`localStorage`/`sessionStorage`/cookie/URL/资源 URL 与网络/console 观测，未伪造 DOM 文案断言。
- 网络观测：`Network.requestWillBeSent`、`requestWillBeSentExtraInfo`（Authorization 只留存在/方案/长度/SHA-256 前缀，绝不保存原文）、`responseReceived`（安全响应头子集、Set-Cookie 存在性）、`dataReceived`、`loadingFinished`、`loadingFailed`；对 `/v1/auth/session` 的响应体仅在 Node 内存解析 token 并只保存长度与 SHA-256 前缀；对 sessions/messages/turns 响应体用 `Network.getResponseBody` 捕获完整 JSON 写入证据（无 token）。对 localStorage/sessionStorage/cookie/URL/资源 URL 做 secret 泄漏扫描，只保存键名、长度与布尔结果，不保存存储值。

### 3.4 每个浏览器的正式操作序列

- **Chrome（READ → WRITE → EDIT，三个独立新会话）**：
  1. 打开首启 origin → 等待 canvas、`POST /v1/auth/session` 200、`GET /v1/sessions` 200（空库）→ 点「对话」。
  2. READ：点「新会话」→ 201 新会话 + GET messages（空）→ 点 composer、输入 READ 文本、Enter → `POST .../messages` 201 → `GET /v1/events` 200 → `POST .../turns` pending → stub 收到 2 个 tool_calls → 两个只读工具顺序执行、各自发出 `tool_result` → stub 第二轮请求已到达并在 3.5s 延迟中 → 向上滚到顶，截图 `read-generating`（此时 turn 仍 pending）→ stub 返回最终文本 → `POST .../turns` 200 completed 300/80 → 截 `read-completed-bottom`、`read-completed-top` → `Page.reload` → 等待新 bootstrap/sessions/messages → 点「对话」→ 截 `read-reloaded-bottom`、`read-reloaded-top`。
  3. WRITE：点「新会话」→ 201 新会话 → 输入 WRITE 文本、Enter → `POST .../turns` pending → stub 返回 `write_file` tool_call → 等审批事件到达，截 `write-pending`（应见批准/拒绝/编辑按钮）→ 真实点击「批准」→ `POST .../approvals/call_write_1` 200 `{"decision":"approve"}` → stub 第二轮请求 → 200 completed 300/80 → 截 `write-completed-bottom/top` → `Page.reload` 并点「对话」→ 截 `write-reloaded-bottom/top`。
  4. EDIT：点「新会话」→ 201 → 输入 EDIT 文本、Enter → 等 `write_file` tool_call → 截 `edit-pending` → 点击「编辑」→ Textarea 编辑序列 → 截 `edit-edited` → 点击「应用编辑」→ `POST .../approvals/call_edit_1` 200 `{"decision":"edit","arguments":{"path":"edit-history.txt","content":"EDITED_BY_HISTORY_E2E_2026-12-30"}}` → stub 第二轮请求 → 200 completed 300/80 → 截 `edit-completed-bottom/top` → `Page.reload` 并点「对话」→ 截 `edit-reloaded-bottom/top`。
  5. 收尾：Browser.close → 停止 CLI → 只读 SQLite 核对 → 停止 stub → 清理。
- **Edge（READ，独立新会话）**：同 READ 步骤（新会话、输入、发送、生成中截图、完成截图、`Page.reload`、刷新后截图）。

## 4. 验收结果

### 4.1 自动化检查计数

| 浏览器 | global（release/CLI/stub/auth/网络/console/安全/hooks） | READ | WRITE | EDIT | DB/工作区 | cleanup | 合计 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Chrome | 30/30 | 20/20 | 20/20 | 24/24 | 18/18 | 4/4 | **116/116** |
| Edge | 30/30 | 20/20 | — | — | 10/10 | 4/4 | **64/64** |

- 两份 JSON 均 `overallPassed=true`、`failedChecks=0`、`fatalError=null`；`checks` 保留全部逐项 `{scenario, phase, id, pass, detail}`，可按需筛选。
- 覆盖点包括：release 静态资源 200 且 Content-Length 等于本次 dist；CLI health/loopback/workspace_tools；三层工具 schema；stub Bearer 校验与无 API key 入请求体；READ 同消息两 tool_calls 与工具结果字段；WRITE 单次 approve 审批 200；EDIT 单次 edit 审批 200 且携带编辑后参数；三场景 turn completed 300/80、消息角色/内容与上游第二请求一致；GET messages 刷新后与 turn 响应一致（READ 5 条、WRITE 4 条、EDIT 4 条）；刷新后无额外 turn、选中会话正确；所有 turn/GET 响应与 DB 中无 `metadata` 原字段或未知 metadata/消息 key；tool_calls 仅 id/name/arguments；tool 仅 tool_call_id/is_error；编辑后 assistant tool_calls 参数与编辑参数一致并出现在历史卡；storage 审计无泄漏；HTTP/console/hooks 无异常；DB 只读核对与工作区文件；进程/目录清理。

### 4.2 READ_CASE（Chrome + Edge）

- **上游/回合**（两浏览器一致）：
  - stub 第 1 个请求 messages 角色 `[user]`，tools 名 `list_files`、`read_file`、`write_file`；响应流包含同一条 assistant 消息的两个 tool_calls：`call_read_list_1/list_files {"path":".","depth":2}`、`call_read_file_1/read_file {"path":"notes/read-target.txt"}`；usage 120/30。
  - stub 第 2 个请求 messages 角色 `[user, assistant, tool, tool]`；assistant 带两个 tool_calls（id/name/arguments 同上），两个 tool 消息 `tool_call_id` 分别匹配、内容分别是目录列表 JSON（含 `alpha.txt`、`notes/read-target.txt`，`truncated:false`）与预置文件 95B 原文；usage 180/50。
  - `POST /v1/sessions/{id}/turns` HTTP 200，`data.status="completed"`、`input_tokens=300`、`output_tokens=80`、`error=null`；`data.messages` 角色 `["assistant","tool","tool","assistant"]`：首条 assistant `content=""` 且 `tool_calls` 两个字段精确；两条 tool 的 `tool_call_id/is_error=false` 精确；最终 assistant 文本含 `READ_CASE_FINAL_OK`。
  - 响应 JSON 无 `metadata` 字段/未知 metadata key/未知消息 key。
- **界面（截图目视）**：
  - **生成中**（`read-generating`）：用户气泡下方两张**临时**工具卡 `list_files`、`read_file`，均显示“调用成功”、参数与结果；底部为“停止 / 正在生成回复…”，**无任何批准/拒绝/编辑按钮**。截取时 turn 请求仍 pending、stub 第 2 个请求尚未结束（证据 `generatingStages.read.pendingTurnRequestCount=1`）。
  - **完成后**（`read-completed-bottom/top`）：顶部显示 `Token 用量: 300 输入 / 80 输出`；转录只显示用户气泡、两张**只读历史工具卡**（“工具调用 list_files / read_file”，绿色“调用成功”，参数 `{"path":".","depth":2}` / `{"path":"notes/read-target.txt"}`，结果摘要完整，无按钮）与唯一一个正常 `助手` 最终气泡。**无空“助手”气泡、无独立重复的“工具结果”气泡**。
  - **`Page.reload` 后**（`read-reloaded-bottom/top`）：重新执行 `POST /v1/auth/session` 200、`GET /v1/sessions` 200、`GET /v1/sessions/{id}/messages` 200（返回 5 条，与 turn 响应+user 一致）；两张历史卡完整恢复（名称/参数/结果/成功状态一致），无空“助手”/重复工具气泡、无审批按钮。Token 用量行在刷新后不显示（当前设计，见 §6.3）。
- **无审批**：READ 会话 `POST /approvals*` 数量为 **0**（Chrome/Edge 均然）；该场景从未显示批准/拒绝/编辑按钮。
- **网络/DB**：刷新后无额外 `POST turns`（`turnsBefore=1 → turnsAfter=1`）；会话列表第一项即当前会话；SQLite（只读）messages 5 条 `user, assistant, tool, tool, assistant`；assistant 第 2 条 metadata 仅 `{"tool_calls":[...精确两项...]}`，tool 第 3/4 条 metadata 仅 `{"tool_call_id":...,"is_error":false}`，user 与最终 assistant metadata 为 NULL；API 投影与 DB 逐字段一致；`run_events` 类型 `usage, tool_call, tool_call, tool_result, tool_result, text×3, usage, done`。

### 4.3 WRITE_CASE（Chrome）

- **审批**：先截 `write-pending`——临时卡 `工具调用 write_file`，状态“等待审批”，原参数 `{"path":"history-approved.txt","content":"APPROVED_HISTORY_WRITE_CONTENT_2026-12-30"}`，显示“批准 / 拒绝 / 编辑”三个按钮（证明审批入口正常，且临时卡与历史只读卡不同）。真实点击“批准”后产生**恰好 1 次** `POST /v1/sessions/{id}/approvals/call_write_1` HTTP 200，请求体 `{"decision":"approve"}`（无 arguments）；无其他 approvals 请求。
- **回合/上游**：turn HTTP 200 completed 300/80，messages 角色 `["assistant","tool","assistant"]`；assistant 的空 content + 单个 tool_calls `call_write_1/write_file/WRITE_ARGS`；tool `tool_call_id=call_write_1`、`is_error=false`、结果 `{"bytes":41,"path":"history-approved.txt","replaced":false}`；最终文本含 `WRITE_CASE_FINAL_OK`。stub 第 2 个请求角色 `[user, assistant, tool]`，assistant 回放原始 WRITE_ARGS，tool 结果与上述一致；usage 首轮 120/30 + 次轮 180/50。
- **完成后界面**（`write-completed-bottom/top`）：Token 用量 300/80；用户气泡后为**唯一 `write_file` 历史卡**：绿色“调用成功”，参数完整显示 `{"path":"history-approved.txt","content":"APPROVED_HISTORY_WRITE_CONTENT_2026-12-30"}`，结果 `{"bytes":41,"path":"history-approved.txt","replaced":false}`；**卡片上没有任何批准/拒绝/编辑按钮**；下方唯一正常“助手”最终气泡；无空“助手”气泡、无独立“工具”气泡。
- **`Page.reload` 后**（`write-reloaded-bottom/top`）：GET messages 返回 4 条 `user, assistant, tool, assistant`，与 turn 响应一致；同一会话同一 `write_file` 历史卡恢复（成功状态、参数、结果一致），仍无任何审批/编辑按钮、无空“助手”/重复工具气泡；无额外 turn（1→1）；session 列表第一项为当前会话。
- **DB/工作区**：SQLite 只读核对该会话 4 条消息 metadata 分别 `NULL`、`{"tool_calls":[{"id":"call_write_1","name":"write_file","arguments":"..."}]}`、`{"tool_call_id":"call_write_1","is_error":false}`、`NULL`；turns 1 条 completed 300/80；`run_events` 含 `tool_call, approval, tool_result, usage×2, text×3, done`（kind 计数 `tool_call=1, tool_result=1, approval=1`）。工作区 `history-approved.txt` 实际存在，内容为 `APPROVED_HISTORY_WRITE_CONTENT_2026-12-30`，**41 字节**，与结果 JSON 一致；只读种子文件未变。

### 4.4 EDIT_CASE（Chrome，可选路径）

- **编辑真实输入**：
  - 点“编辑”后隐藏 `<textarea>` 聚焦且值 === 原始参数 `{"path":"edit-history.txt","content":"ORIGINAL_EDIT_CONTENT_BEFORE_APPROVAL"}`。
  - `Ctrl+A` 后 DOM selection 为 `0 .. 原始 JSON 长度`；`Backspace` 后值为空；逐字符 `Input.insertText` 后 textarea 值逐字符等于 `{"path":"edit-history.txt","content":"EDITED_BY_HISTORY_E2E_2026-12-30"}`（`edit-edited` 截图可见完整编辑后 JSON 与“应用编辑/取消编辑”按钮）。
  - 点击“应用编辑”后恰好 1 次 `POST .../approvals/call_edit_1` HTTP 200，请求体 `{"decision":"edit","arguments":{"path":"edit-history.txt","content":"EDITED_BY_HISTORY_E2E_2026-12-30"}}`（`decide` 返回 200）。
- **回合/上游**：turn completed 300/80，messages 角色 `["assistant","tool","assistant"]`；assistant 的 `tool_calls[0].arguments` 已是**编辑后参数**（`serde_json` 规范化键顺序：`{"content":"EDITED_BY_HISTORY_E2E_2026-12-30","path":"edit-history.txt"}`）；stub 第 2 个请求中 assistant.tool_calls.arguments 与持久化/API 值逐字符相同且解析后等于编辑参数；tool 结果 `{"bytes":32,"path":"edit-history.txt","replaced":false}`（`is_error=false`）；最终文本含 `EDIT_CASE_FINAL_OK`。
- **完成后与刷新后界面**：`edit-completed-bottom/top` 与 `edit-reloaded-bottom/top` 中历史卡 `工具调用 write_file` 为绿色“调用成功”，参数显示**编辑后的 JSON**（content=EDITED_BY_HISTORY_E2E_2026-12-30，path=edit-history.txt，键顺序规范化），结果 bytes=32；**无批准/拒绝/编辑按钮**，无空“助手”/独立工具结果气泡。刷新后 GET messages 4 条与完成时一致，无额外 turn（1→1），历史卡参数仍为编辑后值。
- **DB/工作区**：SQLite 只读核对 assistant 的 metadata 中 `tool_calls.arguments` 即为编辑后 JSON，tool metadata `tool_call_id=call_edit_1/is_error=false`；`run_events` `tool_call=1, approval=1, tool_result=1`；工作区 `edit-history.txt` 内容逐字符等于 `EDITED_BY_HISTORY_E2E_2026-12-30`，**32 字节**。
- 结论：Edit 路径（含历史卡参数应为编辑后参数）通过。

### 4.5 网络、console 与存储/密钥证据

**Chrome（43 个请求）**

| 方法 + 路径 | 次数 | 状态 |
| --- | ---: | --- |
| `GET /`、`GET /chiron_web.js`、`GET /chiron_web_bg.wasm` | 各 4 | 均 200（首开 + READ/WRITE/EDIT 三次刷新各 1 次） |
| `POST /v1/auth/session` | 4 | 均 200；均无 Authorization |
| `GET /v1/sessions?limit=100&offset=0` | 7 | 均 200 |
| `POST /v1/sessions` | 3 | 均 201 |
| `GET /v1/sessions/{id}/messages` | 6 | 均 200（每会话新建后空 1 次 + 刷新后 1 次） |
| `POST /v1/sessions/{id}/messages` | 3 | 均 201 |
| `GET /v1/events?session_id={id}` | 3 | 均 200，回合完成/审批后由客户端关闭（`ERR_ABORTED`，预期） |
| `POST /v1/sessions/{id}/turns` | 3 | 均 200、completed 300/80 |
| `POST /v1/sessions/{id}/approvals/call_write_1`、`.../call_edit_1` | 2 | 均 200；客户端不读响应体（Content-Length 41；`ERR_ABORTED`，预期） |

**Edge（17 个请求）**：`GET /`、`GET /chiron_web.js`、`GET /chiron_web_bg.wasm` 各 2 次均 200；`POST /v1/auth/session` 2 次均 200（无 Authorization）；`GET /v1/sessions` 3 次均 200；`POST /v1/sessions` 1 次 201；`GET .../messages` 2 次均 200；`POST .../messages` 1 次 201；`GET /v1/events` 1 次 200 后预期 `ERR_ABORTED`；`POST .../turns` 1 次 200 completed 300/80。

- **HTTP 4xx/5xx：0**（Chrome 37×200 + 6×201；Edge 15×200 + 2×201）。
- **loadingFailed**：Chrome 5 个、Edge 1 个，全部为 200 后客户端主动取消：`/v1/events`（Chrome 3/Edge 1）与 `/approvals/*`（Chrome 2）。`abnormalLoadingFailures=[]`。
- **console**：Chrome 16 info + 20 warning，Edge 8 info + 10 warning（已知 WebGPU 初始化 info 与 mono 字体回退 warning）；**console.error=0**；`Runtime.exceptionThrown=0`；`Log.entryAdded` 中 Chrome 4 条 / Edge 2 条 warning（`powerPreference` 在 Windows 被忽略），**error=0**；页面 hook 累计 `window error=0`、`unhandledrejection=0`。
- **鉴权/token**：每个受保护 `/v1` 请求均 `Authorization: Bearer`，其 SHA-256 前缀属于本次页面加载获得的 token；bootstrap 请求均无 Authorization；每次页面加载都新发 token（长度 71；Chrome 4 个前缀 `13f2166fd2f183be`、`09e2b0724e62234b`、`cd52f7345c7497d3`、`3a14489f47ed3243`；Edge 2 个前缀 `14bb96a22d6bd7cb`、`515b62f9629e3888`）；bootstrap 响应均无 `Set-Cookie`。
- **存储审计**：Chrome 18 个时点 / Edge 6 个时点，`localStorageKeys=[]`、`sessionStorageKeys=[]`、`cookieLength=0`、URL 无 query、`storageLeakCount=0`（未见 dummy key 或 gateway token）。
- **证据密钥扫描**：最终两份 JSON 递归/正则扫描 `stubKeyPatternHits=0`、`rawBearerTokenPatternHits=0`；`evidenceSecretScan` 记录；`stubKeyInEvidence=false`、`issuedTokensInEvidence=0`；CLI/browser 日志均不含 stub key（`{logsContainStubKey:false, browserLogsContainStubKey:false}`）；stub 每个请求 `authorizationBearerOk=true`、`requestBodyContainsApiKey=false`。证据中只保留 token 长度、SHA-256 前缀、Authorization 指纹，不保存 key/token 原文。

### 4.6 SQLite 只读核对与工作区

- Chrome：`openMode="read-only"`、`PRAGMA integrity_check=["ok"]`、`user_version=4`；3 个会话、13 条消息（READ 5 + WRITE 4 + EDIT 4）、3 个 turns（均 completed 300/80）、28 条 run_events。Edge：1 个会话、5 条消息、1 个 turn（completed 300/80）、10 条 run_events。
- 三场景 DB messages 与刷新后 GET messages **逐条一致**（id/seq/role/content）；assistant-tool-call 消息 metadata 仅白名单 `tool_calls`（id/name/arguments 与 API 相等）；tool 消息 metadata 仅 `tool_call_id/is_error`（与 API 相等）；user 与最终 assistant 的 metadata 为 NULL；GET messages 与 turns 响应无 `metadata` 字段。DB 中文内容与 API 一致（见 §6.2 UTF-8 修复）。
- 工作区最终文件：
  - Chrome：`alpha.txt` 23 B（未变）、`notes/read-target.txt` 95 B（未变）、`history-approved.txt` 41 B（内容 `APPROVED_HISTORY_WRITE_CONTENT_2026-12-30`）、`edit-history.txt` 32 B（内容 `EDITED_BY_HISTORY_E2E_2026-12-30`）；无其他文件。
  - Edge：`alpha.txt` 23 B、`notes/read-target.txt` 95 B（均未变），无其他文件（只读工具未改写工作区）。

## 5. 截图（均为原始 canvas 截图；人工目视通过，`manualVisualReview.byScreenshot` 逐图记录）

Chrome 153：

![Chrome READ 生成中：两张临时工具卡均“调用成功”，无审批按钮](browser-e2e-history-chrome-read-generating.png)

![Chrome READ 完成后顶部：Token 300/80，两张只读历史卡，无空助手气泡](browser-e2e-history-chrome-read-completed-top.png)

![Chrome READ 完成后底部：历史卡 + 唯一最终助手气泡，无重复工具结果气泡](browser-e2e-history-chrome-read-completed-bottom.png)

![Chrome READ Page.reload 后顶部：两张历史卡恢复，无审批按钮](browser-e2e-history-chrome-read-reloaded-top.png)

![Chrome WRITE 等待审批：临时卡带批准/拒绝/编辑按钮](browser-e2e-history-chrome-write-pending.png)

![Chrome WRITE 完成后：唯一只读 write_file 历史卡，带参数/结果，无按钮](browser-e2e-history-chrome-write-completed-bottom.png)

![Chrome WRITE Page.reload 后：同一历史卡恢复，无按钮](browser-e2e-history-chrome-write-reloaded-top.png)

![Chrome EDIT 实际编辑：Textarea 中编辑后的完整 JSON](browser-e2e-history-chrome-edit-edited.png)

![Chrome EDIT 完成后：历史卡参数为编辑后的参数，结果 bytes=32](browser-e2e-history-chrome-edit-completed-bottom.png)

![Chrome EDIT Page.reload 后：编辑后参数与结果保持，只读无按钮](browser-e2e-history-chrome-edit-reloaded-bottom.png)

Edge 159：

![Edge READ 生成中：两张临时工具卡，无审批按钮](browser-e2e-history-edge-read-generating.png)

![Edge READ 完成后：Token 300/80，两张只读历史卡](browser-e2e-history-edge-read-completed-top.png)

![Edge READ Page.reload 后顶部：同一两张历史卡恢复，无空助手/重复工具气泡](browser-e2e-history-edge-read-reloaded-top.png)

> 其余 `*-top`/`*-bottom`/`*-reloaded-*` 截图（共 21 张 PNG）均在 `reports/`，见 §9 清单；Chrome WRITE/EDIT 及 Edge READ 的部分 top/bottom 因内容不足一屏而逐字节相同（同一画面）。

## 6. 发现、根因与调试说明

### 6.1 产品 bug / 根因

- **未发现本次待验收改动的产品 bug**；因此本任务没有任何产品源码修改（符合“不改源码、只保留证据”的约束）。
- 验收重点（空“助手”气泡、独立重复“工具结果”气泡、历史卡缺失/重复、参数截断异常、历史卡残留审批按钮）在 Chrome 的 READ/WRITE/EDIT 与 Edge 的 READ 中均**未复现**：
  - 完成后/刷新后，`assistant.tool_calls` 被纯函数 `history_rows` 归约为只读工具卡，空 content 的 assistant 不再生成气泡；配对的 `tool` 消息结果被消费到卡片中，不再单独渲染“工具”气泡；历史卡与临时 `chat_tool_card` 是两套不同渲染路径，历史卡不绑定任何 Approve/Reject/Edit 回调。
  - 原 bug（上一轮报告 §7.2：持久化 transcript 不显示工具调用名/参数、空“助手”气泡、独立工具结果气泡）的修复在本轮真实浏览器中生效；DB→API→UI 全链路一致。
  - 参数摘要截断：三个场景参数/结果均短于 400/600 字符上限，完整显示；未观察到异常截断或布局裁切（滚动时顶部首卡被滚动容器裁剪属正常滚动位置，在 top/bottom 两张截图中可见完整内容）。
- **Token 用量在刷新后不显示**：与既有设计一致（`ChatState` 在 hydration/刷新时清空内存 usage；本轮未要求持久化用量）。完成后同一回合正常显示 300/80；刷新后该行消失，不视为本轮回归。

### 6.2 驱动调试失败（非产品回归，均不纳入最终证据或已修正）

- **可选 `--followup` 调试运行**（Chrome，`--followup --keep-temp`）：曾出现 120 checks 中 7 项失败，全部归因于临时驱动断言/取样逻辑，而非产品：
  1. `waitTurnComplete` 没有用发送时间/顺序游标，followup 回合复用了首回合 turn 响应，导致 followup tokens 显示 300/80（实际首回合值）；截图中 READ 历史卡与气泡表现正常。
  2. 基础场景检查在运行末尾读取“最新 GET messages”（followup 后 7 条）却按首回合 4 条校验，导致 `items=7` 的 4 项 compare 失败。
  3. followup 完成后驱动未等待新的 GET messages，误读了 followup 前 5 条快照。
  4. reload 校验把 5 条旧快照与 7 条新快照混比。
  5. `--keep-temp` 使目录保留是调试预期；该次驱动在 keepTemp 时清理断言为通过（4/4），正式运行使用 `keepTemp=false` 并验证 `runRootRemoved=true`。
  - 按 lead 要求，最终**采用不带 followup、不带 keep-temp 的干净正式运行**保存证据；该 followup 调试运行的 4 张孤立 PNG 已删除，不纳入最终 JSON。可选 followup 覆盖未包含在最终结论中。
- **探索运行作用域错误**：首次 READ 探索在证据汇总阶段因驱动 `initialWorkspace` 定义在 `main()` 内而无法访问，未写出 JSON；修正临时驱动后重跑。与产品无关。
- **DB 证据中文乱码**：临时 `dbdump.py` 在 Windows 默认以 GBK 写 stdout，被 Node 按 UTF-8 解码，导致初版证据中 DB content 显示乱码（API 中文正确、metadata 校验通过）；改为二进制 UTF-8 输出并设置 `PYTHONUTF8=1` 后重跑；最终证据中 DB 与 API 中文逐字符一致。
- **dbdump/DB 无其他写入**：只读连接 `mode=ro` + `PRAGMA query_only=ON` 仅打开复制到 `dbcheck/` 的临时 DB 文件。

### 6.3 其他观察

- 同一 assistant 消息中的两个只读 tool_calls 按 engine 运行时顺序执行并逐条发出/落库（README 旧报告的同样描述）；本报告覆盖“同一消息多个工具调用”，不声称并行执行。
- `POST /approvals/*` 响应在 CDP 中显示 `net::ERR_ABORTED`：wasm 客户端有意不读 2xx 响应体（与旧报告一致，属预期客户端行为，不是失败）；`/v1/events` 在回合终态后由 UI 主动关闭，同样为预期。
- 本任务没有跑全 workspace 的 cargo test/clippy/fmt；仅构建 wasm + debug CLI 并做 E2E，未触碰实现 agent 已跑的目标单测/clippy 结论。

## 7. 清理状态

- 正式运行的浏览器均通过 CDP `Browser.close` 关闭：`browser.exited=true`、`exitCode=0`；独立 profile 随 run 目录删除。
- CLI 由驱动 `SIGTERM` 停止：`cli.exited=true`、`signal="SIGTERM"`、`timedOut=false`（Windows 上 Node `exitCode=null`、`signalCode=SIGTERM`）；stub 服务器关闭（`stub.closed=true`）。
- 两个正式 run 目录均 `keepTemp=false`、`runRootRemoved=true`、`runRootExistsAfterCleanup=false`（Chrome run `chrome-final-chrome-2026-12-30T02-15-12-884Z`，Edge run `edge-final-edge-2026-12-30T02-16-28-155Z`）。
- 收尾时整个 `%TEMP%\chiron-browser-e2e-history`（含 `driver.mjs`、`dbdump.py`、构建日志、pre-build hash 记录、运行日志与空 runs 目录）已递归删除；核验 `TEMP_ROOT_EXISTS_AFTER=False`。没有残留 `chiron-cli.exe` / 指向该临时 profile 的 headless Chrome/Edge / stub 进程。
- `reports/browser-e2e-history-*` 是唯一保留物：1 份报告（本文件）+ 2 份 JSON + 21 张 PNG，均未跟踪、未提交；`dist/` 保持 ignored；未 commit/checkout/stash；未触碰真实 appdata。

## 8. 未覆盖项与残留风险

- **可选 followup 场景**未纳入最终证据（调试运行因驱动断言错误被排除；见 §6.2）；因此“追加一个后续文本回合后旧历史卡不重复/顺序正确”的额外覆盖需后续补验。本轮已验证的基础场景（每个场景完成后与 Page.reload 后）均无重复。
- Edge 仅覆盖 READ（完成 + 刷新）；WRITE 审批与 EDIT 仅在 Chrome 覆盖，未在 Edge 复核。
- 未做真实浏览器中的 `write_file` Reject、工具失败（“调用失败”）、未配对结果（“未完成”）、超长参数（>400 字符）/超长结果（>600 字符）截断与换行、窗口 resize/窄屏/高 DPI、移动触摸、IME composition、RTL、Firefox/Safari/WebKit、macOS/Linux、桌面带 GPU 窗口；未验证并行工具调用、审批等待中刷新/重启、取消/超时/断线重试。
- 未验证真实外部 OpenAI/TLS/代理/重试/超时；stub 是 loopback 本地服务，模型名与 key 为临时值。
- 构建是带缓存的增量 release 构建（78.16s 外层 / 58.69s cargo），非冷构建；未启用 wasm-opt/LTO/strip，未评估体积/性能优化。
- AppShell 是 canvas：所有 UI 文案/卡片存在性/按钮有无/空气泡判断为**截图目视**，未做 DOM/AX 文本断言或屏幕阅读器验证；`document.cookie` 为 JS 可见 cookie，未用 CDP 单独枚举 httpOnly jar（bootstrap 响应 `Set-Cookie` 观测为 0）。
- 本任务未重新运行 cargo 单测/clippy/fmt（由实现 agent 负责）；验证期间并发的 `docs/overhand.md` 改动非本任务所为，未纳入结论。

## 9. 证据文件清单（均新增、未跟踪、位于 `reports/`）

### 9.1 JSON 与报告

| 文件 | 字节 | SHA-256 | 说明 |
| --- | ---: | --- | --- |
| `browser-e2e-history-smoke.md` | 本报告 | — | 方法、结果、调试说明、清理与未覆盖项 |
| `browser-e2e-history-chrome.json` | 327,880 | `62ed241844bdb623e054a4113e20abf1bd59a07697468644c69d29638bcac36a` | Chrome 完整证据：116/116 checks、43 网络请求、6 个 stub 上游请求、turn 响应、GET messages、approvals、DB 只读 dump、18 次 storage 审计、16 张截图人工复核、cleanup、driverDebugNotes；不含 key/token |
| `browser-e2e-history-edge.json` | 109,505 | `4466477ebbf3dd6694d81cf00297bbbad1b801c3ee2914c2b680118df0ddffb1` | Edge 完整证据：64/64 checks、17 网络请求、2 个 stub 上游请求、DB dump、6 次 storage 审计、5 张截图人工复核；不含 key/token |

> JSON 中的 `checks` 为逐项检查数组；`manualVisualReview` 含逐截图、逐场景目视结论；`evidenceSecretScan` 为独立密钥模式扫描结果；`driverDebugNotes` 如实记录被排除的调试运行及原因。

### 9.2 截图（21 张，均 1418×802 PNG）

Chrome（16 张）：

| 文件 | 字节 | SHA-256 |
| --- | ---: | --- |
| `browser-e2e-history-chrome-read-generating.png` | 84,059 | `46c1ef00621d924235095f14edf8f2e5823c8c8b140f1b946ac74311777a414c` |
| `browser-e2e-history-chrome-read-completed-bottom.png` | 92,588 | `623a69f781bdcfc61cf6624e5fbbdaa510fd0bc9e8a5d57859e8c207fdd48bf6` |
| `browser-e2e-history-chrome-read-completed-top.png` | 80,344 | `39b0b9d1e00c1a4f532c4d07850c88b07ba4170868b7e45058c0f58cc682a18b` |
| `browser-e2e-history-chrome-read-reloaded-bottom.png` | 90,580 | `41274eb8134e4e3a0893c47f871f0e2c10b759fe6a4af0766642accd0a9b8f95` |
| `browser-e2e-history-chrome-read-reloaded-top.png` | 82,266 | `d926dbc21e42d54baf0b79786915ef21333019295e151c285dcc73761a385bb0` |
| `browser-e2e-history-chrome-write-pending.png` | 71,820 | `45b6fdf55c6f598b5d1e825894939edaa728998b66aec3a0b0eedcecdc15a4d3` |
| `browser-e2e-history-chrome-write-completed-bottom.png` | 87,700 | `8bd333271e46e19229e0496dfa9ce04db7244725b7dceae57b7cd5b17445c26f` |
| `browser-e2e-history-chrome-write-completed-top.png` | 87,700 | `8bd333271e46e19229e0496dfa9ce04db7244725b7dceae57b7cd5b17445c26f` |
| `browser-e2e-history-chrome-write-reloaded-bottom.png` | 85,181 | `79c6c2651ac6c9188320fb27c839db9327d5dc8cf427c461cec047a397c8b530` |
| `browser-e2e-history-chrome-write-reloaded-top.png` | 85,165 | `66e4c45eb816f634732e4c993287f798083468f5621c09e5fdfc7b077eb7c249` |
| `browser-e2e-history-chrome-edit-pending.png` | 74,467 | `21fc595809cbcff266f0a76220c112eed90c6414de5906add7acb4c9529666da` |
| `browser-e2e-history-chrome-edit-edited.png` | 81,654 | `17197ab62e5b0d49df2023b028574b232b5df6e2a1362e47fe0c805198f9e9af` |
| `browser-e2e-history-chrome-edit-completed-bottom.png` | 87,534 | `60d29f3d32c1defedd8e1b6b024e6412d3cbfcb587c57882faea1d28a4634d10` |
| `browser-e2e-history-chrome-edit-completed-top.png` | 87,534 | `60d29f3d32c1defedd8e1b6b024e6412d3cbfcb587c57882faea1d28a4634d10` |
| `browser-e2e-history-chrome-edit-reloaded-bottom.png` | 84,967 | `72e2627d6a680a81d1ee0de2ba3b4db410c06b8f44821ebd05b718a9e86c8766` |
| `browser-e2e-history-chrome-edit-reloaded-top.png` | 84,950 | `7c930d63cc82e02b580a82753d00ac8ec8422e9a19f0bcdfddd4d3e39aa25666` |

Edge（5 张）：

| 文件 | 字节 | SHA-256 |
| --- | ---: | --- |
| `browser-e2e-history-edge-read-generating.png` | 84,053 | `73fbf21de0849b44cc8f7c38d425c2e178909d40ee25e37ea8d3ec23c6454de0` |
| `browser-e2e-history-edge-read-completed-bottom.png` | 92,576 | `df1243a0820b7749e02d0f43545147fcd4f887710d9b60e0acb634867732ddad` |
| `browser-e2e-history-edge-read-completed-top.png` | 80,338 | `6e9acb0d9bfc0cef6fa16aed1f7bf6e4467d51cf780a1750b7144dd21837f3bf` |
| `browser-e2e-history-edge-read-reloaded-bottom.png` | 90,567 | `68771bf8079c2c7ed10bdbe5bda1d4faed6b31aea7dd10d6f3b449a36ae80d1f` |
| `browser-e2e-history-edge-read-reloaded-top.png` | 82,259 | `0b4685e78d163e9709fa803b607a16bcc05c6fd063b24f2b3b9f879af072d1c6` |

- 复现所需的 stub/驱动未入库（收尾已删除）；关键参数（浏览器路径、视口 1418×802 DPR 1、CLI/health、stub 行为与 usage、场景文本、预览断言、DB 路径与查询）均在 §2–§4 及两份 JSON 中完整记录。
