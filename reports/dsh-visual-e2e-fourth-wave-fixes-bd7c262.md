# DSH 第四波修复复验 — `bd7c262` 阶段报告（Chrome 阻断）

> **状态：阻断，等待 hotfix。** 本文件只记录 `bd7c262` 上已完成的 Chrome 证据；Edge 轮次按 Lead 指示在确认根因后暂停，未运行。最终的 `dsh-visual-e2e-fourth-wave-fixes.md/.json/-chrome.json/-edge.json` 将在新 hotfix commit 上重建、复验后写入；本文件及 `-bd7c262*` 证据保留，不覆盖既有 `f5699d3` / `5d8c655` 报告。

## 1. 被测提交与构建

- 被测提交：**`bd7c2628eafccdffbd9fc60b786830d0d4eebff0c039524c2ea0ca1ec4055709`（`bd7c262`）**，父 `3108086254cd55454ee5160202451470bd9e2a728194215a76f826f588538698`（`3108086`），分支 `gpui-kit`。
- 构建：独立 clean detached worktree `C:\Users\athenavi\AppData\Local\Temp\chiron-dsh-fourth-wave-fixes\wt`（HEAD `bd7c262`，`git status --porcelain` 空），未用主工作树源码；`CARGO_TARGET_DIR=D:\desket\compare\chiron\rust\target` 仅作构建缓存。
- 构建命令：`build-wasm.ps1 -BuildProfile release`（日志 `Finished release profile ... in 1m 48s`）与 `cargo build -p chiron-cli`（日志 `Finished dev profile ... in 1m 16s`），均 exit 0。
- 产物：
  - `chiron_web_bg.wasm`：33,211,443 B，SHA-256 `d3e617c79ca4a0b31d9f2630b979d3c962eb24f0babe22861edba7d776e68cae`
  - `chiron_web.js`：178,979 B，SHA-256 `3b374b183251874d987f84257581f6c90da1de9b9da69366268f22b32cef45ab`
  - `index.html`：4,089 B，SHA-256 `674ab73ea5523dfe8b04637070ce5d6454c846321dfe3f1ae9e908f086ae71b7`
  - debug `chiron-cli.exe`：19,300,864 B，SHA-256 `373c573c4ff326368e3f71288e2378809c36b34829013cc529054570a26b923f`，`chiron-cli 0.1.0`
- CLI 用新 `--config <chiron.json>`（`schemaVersion:1`、`local_bootstrap:true`、`marketIndex`、`mediaRoot`）启动；真实环境 fallback provider（`CHIRON_OPENAI_*`）启用，同源托管 release wasm。夹具真实 API 种子成功：owner、3 会话（1 成功 / 2 失败）、1 KB+2 文档、2 记忆、2 技能、1 个已启用 Agent、1 媒体、2 条未读通知。

## 2. Chrome 首轮结果（自动断言 17/18，阻断 1 项）

- 浏览器：Chrome 153.0.8010.53，headless，视口 1418×802，DPR 1；真实 CLI + 本机 SSE stub。
- 31 张截图；56 个网络请求（50 个 API）；36 个响应体摘要；`console.error` **1**、JS 异常 **1**、window error/unhandled rejection 0；HTTP 错误（含 401）**0**；loadingFailed 1 条 = 真实登出 `DELETE /v1/auth/session` 的 204 响应被 Chrome CDP 记为 `net::ERR_ABORTED`（与本项目旧观察一致）；无未预期 HTTP/加载错误。
- 自动技术期望 **17 通过 / 1 失败**；唯一失败是“chat turn POST 200 超时”，即下方阻断。
- 完整原始记录：[`dsh-visual-e2e-fourth-wave-fixes-bd7c262-chrome.json`](dsh-visual-e2e-fourth-wave-fixes-bd7c262-chrome.json)；截图：[`chrome/`](dsh-visual-e2e-fourth-wave-fixes-bd7c262/chrome/)。

### 2.1 已通过 / 已确认

| 项目 | 结果 | 证据 |
| --- | --- | --- |
| 15 导航页 + Chat 基线安装与渲染 | Chrome 已生成并人工核验全部页面截图（Home、Workbench + README 预览 GET 200、Knowledge、Memory、Skills、Agents、Plugins、Market、Media、Models、Notifications、Billing、Profile、Settings、Admin Users/Audit、Chat）；Chat 发送前未出现 wasm panic | `01-home` … `18-chat-initial` |
| **Agents → Chat 刷新修复** | **通过（Chrome）**：点击 Agent 运行，`POST /v1/agents/{id}/run` 200（session `sess_f485af2283ff6ab8f36412dfe153f77b`，结果 completed）；运行期触发且仅触发 **1 次** `GET /v1/sessions` 200（itemCount 3 → 4）；之后切回 Chat 不再追加 `/v1/sessions`，无循环（等待 2 秒仍为 1 次）；回到 Chat 时新会话“第四波修复验收代理”立即出现在侧栏、无需整页 reload；当前选中仍为 Blank Draft，未发送草稿仍在 composer；点击新会话行，真实 `GET /v1/sessions/sess_f485.../messages` 200，加载出运行消息与回复 | 截图 20–23；JSON `expectations` 中 8 项相关断言全部通过 |
| **暗色 Markdown 表格可读性** | **通过（Chrome，视觉+源码）**：stub 的 Agent 回复含标题、粗体/斜体、链接、列表、rust 代码块、`inline_code`、3 列表格、原始 HTML；暗色截图中表头/正文/边框/正文文字与 inline code 均可读，行 A/行 B 的 42/7/说明文字清楚；切浅色主题后同一表格仍可读 | 截图 `23-chat-agent-session-loaded`（暗色）、`24-chat-markdown-dark-table`（暗色、新消息待回复）、`27-chat-light-table`（浅色）；源码修复：`chat_markdown.rs` 将 table frame 设为 `palette.bg.layer_1`、header `layer_2`、cell `label.primary` |
| **Settings 主题 + 语言持久化** | **通过（Chrome）**：Settings 点击 Light → 真实 `PUT /v1/preferences` 200；点击 English → 第二次 `PUT` 200；reload 后 `GET /v1/preferences` 返回 `chiron-light` + `en-US`，Home/Settings 仍为浅色/English | `25-settings-light-saved`、`26-settings-light-en`、`28-home-after-reload-prefs`、`29-settings-after-reload` |
| **主题/语言切换不产生 401/竞态** | Chrome 全程 HTTP 0 错误、0 个 401；reload 后仍处于已认证 Home/Settings，无重新进入 LoginPage；没有 auth/get 竞态请求失败 | 结果 JSON `httpErrors=[]`、`unauthorized401Count=0` |
| **真实退出 / LoginPage / 本地 owner 登录** | **通过（Chrome）**：Profile “退出登录”→ 真实 `DELETE /v1/auth/session` 204 → LoginPage（English/Light，含 “Sign in” 与 “Use local owner sign-in (no password)”）→ 点击本地 owner → 真实 `POST /v1/auth/session` 200 → 返回真实会话页；无伪造 token | `30-login-page-after-logout`、`31-after-local-owner-login`；JSON 对应 2 项期望通过 |

补充：截图中“第四波修复验收代理”的 Agent 回复是运行期 stub 真实返回的 Markdown（使用同一份 stub 文本），所以暗色/浅色表格验证不依赖后续失败的 Chat 发送。

### 2.2 阻断项：[P0] Chat 发送触发 wasm trap `SystemTime::now: time not implemented on this platform`

**现象（Chrome，100% 复现一次即阻断）**

1. 在 Chat 选中 Agent 新建会话 `sess_f485af2283ff6ab8f36412dfe153f77b`，输入“请返回含表格与 inline code 的 Markdown，用于暗色主题可读性检查。”并回车。
2. 浏览器真实发出 `POST /v1/sessions/sess_f485.../messages` **201**，并建立 `GET /v1/events?session_id=sess_f485...` **200**。
3. 随后没有发出 `POST /v1/sessions/sess_f485.../turns`，stub 日志也无该回合请求（只保留种子 3 次 + Agent run 1 次共 4 条）。
4. 同一时刻（`2026-12-30T16:43:21.901Z`）出现 `console.error`，`2026-12-30T16:43:21.903Z` 出现 `RuntimeError: unreachable`：
   - console.error：`panicked at library/std/src/sys/time/unsupported.rs:35:9: time not implemented on this platform`
   - JS 异常栈：`std::time::SystemTime::now` → `chiron_client::wasm::HttpChironClient::...` → wasm trap `unreachable`
5. UI 卡在“正在生成回复…”（浅色/English 下为 “Generating a reply…”）；刷新后该用户消息仍在但永远没有助手回复（截图 24、27、31）；刷新后页面其他部分可继续工作。
6. 该回合失败期间没有 HTTP 错误（无 4xx/5xx/401）；它是客户端 wasm panic，不是网络错误。按任务要求已立即上报 Lead，Lead 确认根因：`chiron-client/src/config.rs:684` 的 `sse_jitter_seed()` 使用 `SystemTime::now()`（配置波次新引入，供 `wasm.rs:1968` SSE 重连使用），浏览器 wasm 上不可用；root 正在准备 hotfix。

**影响**：`bd7c262` 在浏览器中 **Chat 真实发送不可用**；这是本波次的 must-pass 阻断，不能用之前的 `5d8c655` 结果替代。Agents、页面、Settings/Preferences、登录等不经过该 SSE jitter 启动路径的操作仍可工作。

**证据**：
- [`24-chat-markdown-dark-table.png`](dsh-visual-e2e-fourth-wave-fixes-bd7c262/chrome/24-chat-markdown-dark-table.png)：用户消息已发出并显示“正在生成回复…”，无回复；同一截图中的暗色表格已修复可读。
- [`27-chat-light-table.png`](dsh-visual-e2e-fourth-wave-fixes-bd7c262/chrome/27-chat-light-table.png)：切浅色后仍 “Generating a reply…”。
- [`31-after-local-owner-login.png`](dsh-visual-e2e-fourth-wave-fixes-bd7c262/chrome/31-after-local-owner-login.png)：刷新/重登后用户消息留存但无助手回复。
- JSON：`exceptions[0].text` 含完整 wasm 栈，`consoleErrors[0].text` 含 `panicked ... time not implemented`；`expectations` 唯一失败为 `chat turn POST 200`；`stubRequests` 无该 Chat 消息；`requests` 可核对无 `/turns`。

**建议修复**：wasm 下 `sse_jitter_seed()` 改用浏览器时钟（如 `js_sys::Date::now()` / `performance.now()`）或通过注入的 callback 提供，不要调用 `std::time::SystemTime::now()`；native 保持现状。hotfix 需要重新产出 release wasm，并以 clean worktree 重新构建。

## 3. 当前覆盖 / 未覆盖

- **已覆盖（仅 Chrome）**：Chrome 首轮 31 张截图；16 页面基线目标、Workbench preview GET、Agents→Chat 修复（含 GET 次数/draft/选择/加载消息）、暗色+浅色 Markdown 表格、主题+语言持久化、真实退出/本地 owner 登录、银行级错误/网络/console 采集。
- **未覆盖 / 暂停**：Edge 轮次（Lead 已确认阻断后按指示暂停）；完整的原定最终双浏览器报告；hotfix 复验；可选的 Profile 改名、Market→Skills、Plugins 启停、Models Provider 等抽检；Settings ar/RTL。
- **未清理（按 Lead 指示保留）**：临时目录 `C:\Users\athenavi\AppData\Local\Temp\chiron-dsh-fourth-wave-fixes`、clean worktree `...\wt`、Chrome 运行中的真实 CLI/stub（用于保留证据/可能继续复现）；尚未做 hotfix 构建或清理。既有 `dsh-visual-e2e*`（f5699d3、5d8c655）报告未被本任务覆盖。

## 4. 下一步（等待 hotfix commit）

1. root 提交 hotfix 后，用新的 clean worktree 在该 commit 上重建 release wasm + debug CLI，记录新哈希。
2. 重跑 Chrome 与 Edge：Agents→Chat 刷新、暗色/浅色 Markdown 表格、15 页+Chat、SSE Chat 真实回复、主题/语言持久化、真实登录/退出；并在新报告 `dsh-visual-e2e-fourth-wave-fixes.md/.json/-chrome.json/-edge.json` 中保留对 `bd7c262` 阻断的解释与链接。
3. 复验通过后清理全部浏览器、CLI、stub、临时 profile、临时目录与 worktree，保留本阶段证据文件。
