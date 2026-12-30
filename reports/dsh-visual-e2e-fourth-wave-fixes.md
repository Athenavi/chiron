# DSH 第四波修复复验：`0b67c2a`（`bd7c262` 阻断已修复）

- 日期：2026-12-31（Asia/Shanghai）；真实 headless Chrome/Edge + 原始 CDP；未改应用代码、未 commit。
- 当前被测：**`0b67c2af01af2483345eec2f71fdb8f69e164f07af94dfcc55e7a9645e839106`（`0b67c2a`）** — 分支 `gpui-kit`，父提交 `bd7c262`。具体完整 hash 为 `0b67c2af01af2483345eec2f71fdb8f69e164f07af94dfcc55e7a9645e839106`。
- 修复提交只改 `rust/crates/chiron-client/src/config.rs`（+21/−5）：wasm32 下 `sse_jitter_seed()` 改用 `js_sys::Date::now()` + 进程内 `AtomicU64` 序号，不再调用 `SystemTime::now()`；native 保持原实现。
- **结论：`0b67c2a` 复验通过。** Chrome 与 Edge 各 16/16 页面、18/18 技术期望、10/10 功能断言通过；Chat 发送/SSE 回合真实返回；Agents→Chat 刷新修复、暗色 Markdown 表格修复均在两浏览器通过；0 console.error、0 JS 异常、0 HTTP/401、0 非预期加载失败。未发现新 panic。
- **历史区分**：`bd7c262` 的 Chrome 首轮是 P0 阻断（Chat 发送触发 wasm trap，Edge 按 Lead 指示暂停）。该阶段报告与证据独立保存为 [dsh-visual-e2e-fourth-wave-fixes-bd7c262.md](dsh-visual-e2e-fourth-wave-fixes-bd7c262.md) / [Chrome JSON](dsh-visual-e2e-fourth-wave-fixes-bd7c262-chrome.json) / [chrome 截图](dsh-visual-e2e-fourth-wave-fixes-bd7c262/chrome/)；本文件及 `dsh-visual-e2e-fourth-wave-fixes*` 的其余主报告是 hotfix 0b67c2a 的结果，未覆盖旧阶段证据。

## 1. 构建与产物（0b67c2a）

独立 clean detached worktree `C:\Users\athenavi\AppData\Local\Temp\chiron-dsh-fourth-wave-fixes\wt-hotfix`（`git status --porcelain` 空；HEAD 0b67c2a）；共享 `CARGO_TARGET_DIR` 仅作缓存。主工作树并发 WIP 未使用。

| 项目 | 结果 |
| --- | --- |
| 构建命令 | `build-wasm.ps1 -BuildProfile release`；`cargo build -p chiron-cli` |
| cargo 日志耗时 | release **1m 49s**；dev **1m 26s**；均 exit 0 |
| wasm | **33,211,297 B**，SHA-256 `9b118538e1c73f916d8384a0a44705bcb38e1ac3ebb4660deab9333a12323357` |
| JS | 178,979 B，SHA-256 `3b374b183251874d987f84257581f6c90da1de9b9da69366268f22b32cef45ab`（与 bd7c262 相同） |
| index.html | 4,089 B，SHA-256 `674ab73ea5523dfe8b04637070ce5d6454c846321dfe3f1ae9e908f086ae71b7` |
| debug CLI | **19,300,864 B**，SHA-256 `14a8c92070be75a804fde8cda8fa4b1da2c091754f2b6108308bbd0e70b6e533`，`chiron-cli 0.1.0` |

对比 bd7c262：wasm `d3e617c7…`（33,211,443 B）→ `9b118538…`；CLI `373c573c…` → `14a8c920…`。CLI 启动沿用新的 typed config（`local_bootstrap:true`、`marketIndex`、`mediaRoot`），环境 fallback provider 启用，同源托管 release wasm。

## 2. 独立夹具与真实运行

每个浏览器 fresh SQLite data、workspace（4 个真实文件）、media 根、market JSON（code-review / release-helper / markdown-lint）、独立本地 SSE stub 和真实 CLI；数据经真实认证 API 种子：owner、3 会话（含成功回合与 2 次失败回合）、1 KB+2 文档、2 记忆、2 技能、1 个已启用 Agent（第四波修复验收代理）、1 媒体文本资产、2 条未读 turn_failed 通知、初始 0 注册 Provider。
真实认证：fresh DB 自动 local-owner bootstrap；Profile 真实退出后出现 LoginPage，本地 owner 按钮点击 `POST /v1/auth/session` 200 重新登录；不伪造认证。stub 仅回环、返回 SSE + Markdown/表格/inline code/原始 HTML + usage 42/18，记录模型、工具与用户消息；不打印/记录 key 原文。

## 3. 0b67c2a 每浏览器结果

| 指标 | Chrome 153.0.8010.53 | Edge 159.0.4402.78 |
| --- | --- | --- |
| 视口 / DPR | 1418×802 / 1 | 1410×805 / 1 |
| 15 导航页 + Chat 基线 | **16/16 通过** | **16/16 通过** |
| 功能/UI 断言（10 项/浏览器） | **10/10 通过** | **10/10 通过** |
| 驱动技术期望（18 项/浏览器） | **18/18 通过** | **18/18 通过** |
| console.error / JS 异常 / window error / unhandled rejection | **0 / 0 / 0 / 0** | **0 / 0 / 0 / 0** |
| HTTP 错误 / 401 / 未预期 HTTP | **0 / 0 / 0** | **0 / 0 / 0** |
| loadingFailed（预期 / 预期外） | **2 / 0**（SSE 正常关闭 + 登出 204 的 CDP 遥测） | **1 / 0**（仅 SSE） |
| 请求 / API / 响应体摘要 | 57 / 51 / 37 | 57 / 51 / 37 |
| 截图 | **31** (+ runtime-info + seed-result) | **31** (+ runtime-info + seed-result) |
| 浏览器退出 / profile | exit 0 / 已删 | exit 0 / 已删 |

> 预期 loadingFailed 的语义：每次成功的 Chat 回合在 `POST /turns` **200** 完成后，客户端关闭 SSE，Chrome/Edge 都把 `GET /v1/events` 记为 `net::ERR_ABORTED`，这是既有正常现象；Chrome 还会把真实登出的 204 DELETE 记录为 `ERR_ABORTED`（服务端 204，功能正常）。没有其它加载失败或 HTTP 错误。浏览器 Log 仅 warning 2 条，console 事件仅 info 8 / warning 10，无 error。

## 4. 必须验证项逐项结果

### 4.1 Agents→Chat 列表刷新修复 — 两浏览器通过

1. Agents 页点击运行，输入真实消息并提交：`POST /v1/agents/{id}/run` **200**，结果 completed。Chrome session `sess_7303596d0403f55030c4a09ddde68002`，Edge session `sess_6f9bda22979937cb35ec5c48253fb6af`（截图 20/21；真实 Agent id：Chrome `agent_01a2c7e22ae60007`，Edge `agent_01a2c7e46e3b0007`）。
2. 运行成功后立即发的 `GET /v1/sessions` **200**：两浏览器均 **恰好 1 次**（会话从 3 条变 4 条，新增 Agent 会话）；在返回 Chat、点击新会话、继续等待后仍为 1 次——无循环；切回 Chat 时未额外发 GET /v1/sessions。
3. 切换回 Chat **未整页 reload**：新会话“第四波修复验收代理”出现在 Sidebar；之前选中的 Blank Draft 仍为当前会话，未被切走；未发送草稿完整保留，未被清空或破坏（截图 19 草稿前、22 刷新后）。
4. 点击新 Agent 会话：真实 `GET /v1/sessions/{newId}/messages` **200**，页面加载并显示真实运行消息与 Agent 回复（截图 23）。Agent 运行结果本身有效（POST 200、completed、结果面板/回复可见）。

### 4.2 暗色 Markdown 表格与 inline code — 两浏览器通过

- stub 的助手回复包含标题、粗体/斜体、链接、无序列表、rust 代码块、`inline_code`、3 列表格（表头“名称/值/说明”，正文“行 A/42/表格正文可读性”“行 B/7/第二行”）以及原始 HTML；原始 HTML 仅以文本显示。
- **暗色**：表头为深色、表体为 DSH `bg.layer_1`，正文文字 `label.primary`；截图 23/24 中表头、两行正文、边框、inline code 都清晰可读，无之前的白底浅字问题。源码派生对比度（WCAG 2.1）：表体 **15.03:1**、表头 **13.34:1**、inline code **10.54:1**；旧 bug 的白底浅字为 **1.05:1**。
- **浅色**：切换 Light 后同一表格仍可读；对比度表体 **18.90:1**、inline code **16.14:1**（截图 27 / 重新登录后的 31）。
- 表格修复在 `chiron-ui/src/shell/chat_markdown.rs`：table frame 显式使用 `palette.bg.layer_1`、header `palette.bg.layer_2`、cell `palette.label.primary`，不再落到 gpui 的浅色 surface 回退。

### 4.3 回归烟测 — 两浏览器通过

- 全部 15 个导航页 + Chat 基线渲染并截图（01–18）；Workbench 点击 README 后 `GET /v1/workspace/file` 200。进入 Chat 发送前无 wasm panic、无 console.error、无异常。
- **Chat 发送 / SSE 回合**：输入消息并回车 → `POST /v1/sessions/{id}/messages` **201** → `GET /v1/events?session_id=…` **200** `text/event-stream`（1,787 B）→ `POST /v1/sessions/{id}/turns` **200**，响应 turn.status **completed**，带 1 条 assistant 消息；stub 收到真实第 5 条请求（model `chiron-e2e-model`、tools `["list_files","read_file","write_file"]`、3 条消息、用户内容为本轮提示）。UI 显示真实回复与 42/18 usage（截图 24/27/31）。
- **真实退出与登录**：Profile 退出 → `DELETE /v1/auth/session` **204** → LoginPage（English/Light，含本地 owner 免密入口）→ 点击本地 owner → `POST /v1/auth/session` **200** → 恢复已认证 Chat（截图 30/31）。
- **主题/语言切换与持久化**：Settings 点击 Light、English 各发真实 `PUT /v1/preferences` **200**；reload 后 `GET /v1/preferences` 返回 `chiron-light`/`en-US`，Home/Settings 仍为浅色/English（截图 28/29）。切换、reload 与后续登录全流程中 **0 个 401、0 HTTP 错误、0 JS 异常**；未出现未认证竞态。
- bd7c262 的 Chat 发送已在新提交恢复：同一流程在 bd7c262 上 1 次 wasm trap，在 0b67c2a Chrome/Edge 上均正常完成并收到模型请求。

### 4.4 可选项覆盖情况（如时间允许）

- Agents 运行结果：已覆盖（4.1）。
- **未在本轮重复**：Profile 改名即时同步、Market→Skills 缓存修复、Plugins read_file 启停、Models Provider 增删/探活、Media 上传等配置波前动作；Settings `ar`/RTL、顶栏 theme toggle 独立测试、真实外部 LLM。见 §6。

## 5. bd7c262 阻断历史（已修复，证据保留）

- 在 bd7c262 的 Chrome（1418×802）中，Chat 发送在 `POST /messages` 201、`GET /v1/events` 200 后触发 wasm trap：console.error 为 `panicked at library/std/src/sys/time/unsupported.rs:35:9: time not implemented on this platform`，JS 异常为 `RuntimeError: unreachable`，栈顶为 `std::time::SystemTime::now` → `chiron_client::wasm::HttpChironClient`；没有 `POST /turns`，stub 没有回合请求，页面卡在“正在生成回复…/Generating a reply…”。
- 根因：`chiron-client/src/config.rs` 的 `sse_jitter_seed()` 使用 `SystemTime::now()`（wasm SSE 路径 `wasm.rs:1968` 调用）；Lead 已确认。bd7c262 Chrome 自动期望 17/18（唯一失败 chat turn POST 200），console.error 1、异常 1、HTTP 0/401 0；Edge 轮次被 Lead 指示暂停。详细记录见 [阶段报告](dsh-visual-e2e-fourth-wave-fixes-bd7c262.md)。
- 修复：`0b67c2a` 只在 `config.rs` 用 `#[cfg(target_arch = "wasm32")]` 分支，wasm 使用 `js_sys::Date::now()` 加 atomic 序号，native 仍用 `SystemTime`。本报告 §3/§4 的 Chrome+Edge 结果即在 0b67c2a 上重新 clean 构建并复验的结果。bd7c262 的 31 张 Chrome 截图与原始 JSON 保持独立位置，不覆盖。

## 6. 已知观察与未覆盖

- **已知低优先观察（非新 bug）**：初始加载每次仍并发两次 local-owner bootstrap `POST /v1/auth/session`，两次均 200（Chrome 16:57:33.272/.276Z，Edge 17:00:02.455/.460Z；reload 后同样成对）；与之前基线观察一致，未在本轮修复。
- **已知信息**：Chrome CDP 将成功登出的 204 `DELETE /v1/auth/session` 记为 `ERR_ABORTED`；Edge 记为 finished。服务端 204，功能正确。
- **未覆盖**：可选项中的 Profile 改名同步、Market→Skills、Plugins 启停、Models Provider、Media 上传等没有在 hotfix 上重跑；Settings ar/RTL、顶栏 theme toggle 独立测试、真实外部 LLM、次级 CRUD（通知清理、改密等）及更多浏览器/性能不在本轮 hotfix 烟测范围。
- 本轮未发现新的 wasm panic、console.error、异常、HTTP 错误或 401。

## 7. 清理与完整性

- CLI/stub：Chrome hotfix（6712/7552）、Edge hotfix（11172/24532）以及先前 bd7c262 Chrome（3012/13564）等本轮启动的进程全部停止；未发现匹配任务临时路径的残留进程。
- 浏览器：两轮 hotfix 均由驱动 Browser.close 关闭，exit code 0，profile 已删。
- 临时目录 `C:\Users\athenavi\AppData\Local\Temp\chiron-dsh-fourth-wave-fixes` 已删除（构建产物、stub、局部日志、profile）；两个 worktree（`wt` bd7c262 与 `wt-hotfix` 0b67c2a）已 `git worktree remove --force`；`git worktree list` 仅剩主库与预先存在、无关的 prunable worktree。端口 43420/43416/56141/56139/17789/17787 等全部释放。
- 本任务未修改应用源码、未 commit/checkout/stash/push；只新增 fixes 报告/证据（另保留先前 bd7c262 阶段文件）。既有 `f5699d3`、`5d8c655` 报告与截图未被覆盖（tracked 基线路径无 diff）。主仓库此时 HEAD `559bb5e`（root 记录 bd7c262 阻断证据的提交）且主工作树有并行 WIP；本任务仅构建/测试独立 clean worktree 的 `0b67c2a`，未触碰主树改动。
- 证据文件：本文件、[`dsh-visual-e2e-fourth-wave-fixes.json`](dsh-visual-e2e-fourth-wave-fixes.json)、[`-chrome.json`](dsh-visual-e2e-fourth-wave-fixes-chrome.json)、[`-edge.json`](dsh-visual-e2e-fourth-wave-fixes-edge.json)、[`{chrome,edge}/`](dsh-visual-e2e-fourth-wave-fixes/)（各 31 PNG + runtime-info + seed-result）；bd7c262 独立历史文件同上。

**最终判定：`0b67c2a` 修复了 bd7c262 的 wasm SSE jitter 阻断；两项第四波 UI 修复和关键回归路径在真实 Chrome 153 与 Edge 159 中全部通过。**
