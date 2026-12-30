# DSH 第四波真实 Chrome/Edge E2E 验收报告（`5d8c655`）

- 日期：2026-12-30（Asia/Shanghai）；每个浏览器独立 fresh fixture，真实 headless 浏览器 + 原始 CDP，未使用 Playwright 等高层封装。
- 被测提交：**`5d8c655a33d5fe5c4f7d435aeca4f71afdd952a283db06400d3183148cfcb6cf`（`5d8c655`）**，分支 `gpui-kit`；父提交 `1068f377e088e0e67ffa6b65770419fa8c4a0121ce043e6a14318c71fe860e24`（`1068f37`），此前已验收基线 `f5699d33f14afee6a524c7b60b1ff2fed329a12de0b473c6d6f6c5be252e4749`（`f5699d3`）。
- 构建方式：独立 clean detached worktree `C:\Users\athenavi\AppData\Local\Temp\chiron-dsh-fourth-wave\wt`（`git status --porcelain` 为空），**未从主工作树构建**；主工作树并发修改与本次构建隔离。构建后已 `git worktree remove --force`。
- 结论：**两浏览器均完成全量页面与关键动作；无 wasm panic/阻断。** 页面检查 **32/32 通过**；驱动技术动作/网络断言 **90/90 通过**；功能/UI 断言 **64 通过 / 4 失败 / 8 未覆盖**（每个浏览器 32 / 2 / 4；每个失败在两个浏览器都复现）。确认 **2 个新 bug**：Agent 运行新建会话须整页刷新才出现在缓存 Chat 列表；暗色主题 Markdown 表格正文不可读。未修改应用源码，未 commit。

## 1. 构建与可追溯产物

| 项目 | 结果 |
| --- | --- |
| release wasm 构建命令 | `powershell -NoProfile -ExecutionPolicy Bypass -File crates\chiron-web\scripts\build-wasm.ps1 -BuildProfile release`（worktree `rust` 下） |
| release wasm 构建 | **exit 0，250.41 s**（cargo `release` 3m44s） |
| debug CLI 构建 | `cargo build -p chiron-cli`：**exit 0，74.30 s**（cargo `dev` 1m13s） |
| 共享构建缓存 | `CARGO_TARGET_DIR=D:\desket\compare\chiron\rust\target`（仅 target；全部源文件来自 clean worktree） |
| wasm | **33,204,942 B**，SHA-256 `3a88a85a0e402808e8bd7b7472376bd5cf09dfd97344ef9b9b81876a38449961`；gzip-6 9,166,390 B |
| JS | **178,979 B**，SHA-256 `102a6031e5f88fdfe06e5e3ba1eea7b2e5231a9753e6a74457a96d1cffb84b2e` |
| index.html | **4,089 B**，SHA-256 `674ab73ea5523dfe8b04637070ce5d6454c846321dfe3f1ae9e908f086ae71b7` |
| dist 合计 | **33,388,010 B** |
| debug CLI | **19,037,184 B**，SHA-256 `27e1275eea8f704921906dde74020dbef263f3c046535a57c49e28980b714b91`；`chiron-cli 0.1.0` |

> 说明：本任务运行期间，主仓库 `gpui-kit` 的 HEAD 被并行 owner 推进到 `b7e7530`（配置审计/生产设计文档）。本次验收的构建与运行始终使用 clean worktree 的 `5d8c655`，与主工作树后续改动隔离；主仓库其他 owner 的 source diff 不属于本任务。本任务未 commit/checkout/stash/push。

## 2. 独立夹具与真实运行

- 每个浏览器使用独立临时 SQLite data、workspace（4 个真实文件）、media 根、market JSON（3 条）、独立本地 SSE stub 和真实 CLI（使用同一份实际构建产物副本），CLI 同源托管 release wasm 与静态资源；Chrome 与 Edge 不共享 data/workspace/media/market。
- 真实 API 种子：3 个会话（含 1 个成功回合与 2 次失败回合）、1 个知识库 + 2 篇文档、2 条记忆、2 个技能、1 个启用 Agent、1 个媒体文本资产、2 个用户、1 条审计、初始 0 个注册 Provider、2 条未读 `turn_failed` 通知。
- 认证：fresh DB 自动走真实 `POST /v1/auth/session` 本地 owner bootstrap；在 Profile 真实退出后出现 LoginPage，再由页面上的“使用本机 owner 登录（免密码）”按钮发起真实 local-owner 登录；不伪造 token/密码。设置强测试密码后该本地入口仍可用（截图 83→84）。
- stub 仅在本机回环，返回 OpenAI-compatible SSE（2 段 thinking + 带标题/粗体/斜体/链接/列表/rust 代码块/表格/原始 HTML 的 Markdown，usage 42/18）；请求日志记录 `model`、`tool_names`、`mode` 与最近用户消息，用于 Provider 切换与工具停用的请求级验证。不打印任何密钥值；表单只填写环境变量名 `CHIRON_OPENAI_API_KEY`。

## 3. 结果总览（两浏览器）

| 指标 | Chrome 153.0.8010.53 | Edge 159.0.4402.78 |
| --- | --- | --- |
| 视口 / DPR | 1418×802 / 1 | 1410×805 / 1 |
| 15 导航页 + Chat 基线 | **16/16 通过** | **16/16 通过** |
| 功能/UI 断言（38 项/浏览器） | **32 通过 / 2 失败 / 4 未覆盖** | **32 通过 / 2 失败 / 4 未覆盖** |
| 驱动技术动作/网络期望 | **45/45 通过** | **45/45 通过** |
| console.error / JS 异常 / window error / unhandled rejection | **0 / 0 / 0 / 0** | **0 / 0 / 0 / 0** |
| HTTP 错误（预期 / 非预期） | **1 / 0**（故意触发错误当前密码 400） | **1 / 0**（同上） |
| 加载失败（预期 / 非预期） | **8 / 0** | **5 / 0** |
| 网络请求 / API 请求 / 抓取响应体 | **123 / 111 / 85** | **123 / 111 / 85** |
| SSE `/v1/events` | 5 条均为 200 `text/event-stream`，正常结束后被客户端关闭（ERR_ABORTED）；约 432–1461 B/流 | 同左 |
| 截图 | **84** 张（+ runtime-info / seed-result） | **84** 张（+ runtime-info / seed-result） |
| 浏览器退出 / profile 清理 | exit 0 / 已删 | exit 0 / 已删 |

- 唯一非预期之外的 HTTP 错误是 **故意提交错误当前密码** 的 `POST /v1/auth/password` 400（`invalid_current_password`）。Chrome 的 DevTools Log 也记录 1 条该 400 的浏览器网络日志（error）；**不是 console.error，不是 JS 异常**；相应 UI 正确显示“当前密码不正确”。`consoleEventTypes` 只有 info 16 / warning 20；页面内 `Runtime.exceptionThrown` 为 0。
- 预期 loadingFailed：每条以 200 建立的 SSE 在回合结束后正常关闭（两浏览器 5 条）；Chrome 另有 3 条 **204 DELETE**（删除会话、删除默认 Provider、退出登录）被 CDP 记为 `ERR_ABORTED`，但同时可见 HTTP 204 响应且 CLI 日志记录 204；Edge 这些 DELETE 为 finished。所有 8/5 条均已按 204/SSE 正常语义归类，非预期加载失败为 **0**。
- 技术动作期望（45 项/浏览器）均通过；功能断言中的 2 个失败是产品级 UI 缺陷，见 §5。

## 4. 逐项验收

### 4.1 页面基线（必须项 1）— 通过 16/16 ×2

| 页面 | 截图（两浏览器同名） | 观察 / 数据 |
| --- | --- | --- |
| Home | 01-home | 真实导航、当前 owner、会话/用量区域正常渲染 |
| Workbench | 02-workbench, 03-workbench-readme-preview | 真实文件树；点 README 后 `GET /v1/workspace/file` 200，预览内容显示 |
| Knowledge | 04-knowledge | 真实 1 个 KB + 2 篇文档 |
| Memory | 05-memory | 真实 2 条种子记忆 |
| Skills | 06-skills-before-market | 真实 2 条技能 |
| Agents | 07-agents | 真实 1 个启用 Agent（第四波验收代理） |
| Plugins | 08-plugins-before-toggle | 真实 3 个工具、Provider、能力信息 |
| Market | 09-market | 真实 3 条本地市场目录 |
| Media | 10-media-baseline | 真实 1 个种子媒体资产；上传控件存在 |
| Models | 11-models-before-provider | 初始 0 个注册 Provider，旧环境变量 Provider 生效，owner 可管理 |
| Notifications | 12-notifications-before-cleanup | 真实 2 条未读失败通知，列表/未读徽标/操作条完整 |
| Billing | 13-billing | 真实 token 用量统计渲染 |
| Profile | 14-profile-before-rename | 真实 owner 身份、账户与资料卡片 |
| Settings | 15-settings-dark-zh | 初始 chiron-dark / zh-CN；阿拉伯语名称缺字（已知） |
| Admin | 16-admin-users, 17-admin-audit | 管理员用户列表（2 用户）与审计页均真实加载 |
| Chat | 18-chat-initial | 默认空会话正常；未发送时无错误 |

所有页面截图均由真实浏览器渲染；每个页面对应 API 的 200 响应记录与响应体摘要保存在各浏览器 JSON 中；无 wasm 启动 panic、无空白页。

### 4.2 Market → Skills 缓存修复复验（必须项 2）— 通过

- Skills 初始 `GET /v1/skills` 200：**2** 条（发布检查清单、第四波验收助手）。
- 在 Market 打开 Code Review 详情并点击“安装到 Skills”：真实 `POST /v1/market/items/code-review/install` **201**（截图 19→20）。
- 返回 Skills，**未点击刷新**：自动新发 `GET /v1/skills` **200**，条目 **3**，包含 Code Review（截图 21；Chrome/Edge 相同）。
- 再点击一次显式刷新：只新增 **1** 次 `GET /v1/skills` 200（无循环），截图 22。
- 旧 `f5699d3` 的“Market 安装后返回 Skills 仍是旧列表、必须手动刷新”问题**已修复**。

### 4.3 Agents 运行（必须项 3）— 运行通过；Chat 列表发现性失败（新 bug）

- 打开已启用 Agent 的运行面板 -> 输入“请用 Markdown 总结第四波验收代理的运行结果。” -> 运行：真实 `POST /v1/agents/{id}/run` **200**（截图 61）。
- 结果面板真实显示：状态“已完成”、会话 ID、Agent 名、Token **42 / 18**、assistant 真实回复（截图 62；Chrome session id `sess_db1d29cc4368f719ce1bb242fa8b5f6a`，Edge `sess_c35ed1783292c1433b20dd1cb4fdfda9`）。无伪造错误。
- 结果文案/接口语义称新会话可在 Chat 找到；但从 Agent 页点回 Chat（不 reload）时，Sidebar 仍是运行前的旧列表（2 条），且 **未发起 GET /v1/sessions**（截图 63）。整页刷新后 `GET /v1/sessions` 200 返回 3 条，包含“第四波验收代理”新会话，打开后其消息可见（截图 71）。详见 §5 bug 1。

### 4.4 Notifications 删除/清空（必须项 4）— 通过

- 初始 2 条未读（来自真实失败回合，截图 12）。
- 单条删除：点垃圾桶 → 确认条（截图 29）；取消 → 无请求，确认条关闭（截图 30）；再次删除并确认 → 真实 `DELETE /v1/notifications/{id}` **200**，列表剩 1、未读/总数变为 1（截图 31，响应体 `deleted/unread/total`）。
- 标为已读：真实 `POST /v1/notifications/{id}/read` **200**，`unread:0`（截图 32）。
- 清空已读：点“清空已读”出现确认（截图 33），取消保留；再次打开并确认 → 真实 `POST /v1/notifications/clear-read` **200**，列表为空（截图 34）。
- 随后 Chat 失败回合产生 1 条新未读通知（截图 57）；清空全部：出现确认（58）→ 取消（59，无请求，列表保留）→ 再次确认 → 真实 `POST /v1/notifications/clear-all` **200**，列表为空且未读徽标消失（60）。两浏览器路径一致。

### 4.5 Plugins 工具启停（必须项 5）— 通过（请求级）；实际工具调用未覆盖

- read_file 行点击“停用”：真实 `PUT /v1/plugins/tools/read_file` **200**，返回工具状态 `read_file enabled=false`（截图 42→43）。
- reload 后再次进入 Plugins：read_file 仍为“已停用”，后续 `GET /v1/plugins` 返回 `enabled:false`（截图 44→45），服务端持久化成立。
- 下一条 Chat 回合（以及之后 Agent 回合）stub 记录的 `tool_names` 从种子阶段的 `["list_files","read_file","write_file"]` 变为 **`["list_files","write_file"]`**（Chrome/Edge 两轮均如此；见各浏览器 JSON 的 `stubRequests`）。因此被禁工具已不再提供给模型。本轮 stub 只返回文本，无法验证模型实际发出 `tool_calls` 后被拒绝，该子项记为未覆盖。

### 4.6 Models Provider 管理（必须项 6）— 通过

- 新增 Provider：表单填写名称 `Fourth Wave Stub`、base URL `http://127.0.0.1:<stubPort>/v1`、环境变量名 `CHIRON_OPENAI_API_KEY`、模型 `fourth-wave-provider-model`；`POST /v1/models/providers` **201**（截图 65→67）。凭据只显示环境变量名，不打印/保存明文 key 值。
- 测试连接：`POST /v1/models/providers/{id}/probe` **200**，`status=ok`（截图 68）。
- 设为默认：`POST /v1/models/providers/{id}/default` **200**；`GET /v1/models/providers` 返回 `effectiveSource:"registry"` 且该项 `isDefault:true`（截图 69）。
- 无需重启即生效：下一 Chat 回合的 stub 请求记录 `model:"fourth-wave-provider-model"`（截图 71→72）。
- 删除默认 Provider：点删除 → 确认（截图 73→74）→ 真实 `DELETE /v1/models/providers/{id}` **204**；UI 回退显示“旧环境变量 Provider（回退）”，`GET` 返回 `effectiveSource:"environment"`、0 项（截图 75）。随后 Chat 回合 stub 记录 **`model:"chiron-e2e-model"`**（截图 76），验证默认恢复/回退成立（Chrome 与 Edge 相同）。

### 4.7 Media 文件选择/二进制上传/图片预览（必须项 7）— 通过（二进制）；文本未重测

- 页面有真实隐藏 `<input type="file">`（点击后由 GPUI Web 动态创建）；CDP 启用 file chooser 拦截并取得 `backendNodeId`，对真实 96×64 PNG（`sample-e2e.png`，497 B，SHA-256 前缀 `b97a7570f591cf15`）执行 `DOM.setFileInputFiles`，未替换 API 或伪造媒体数据。
- 选中后 UI 显示真实文件名、`image/png`、497 B（截图 24）；点击上传 → `POST /v1/media` **201**（截图 25）。
- 列表出现 `sample-e2e.png` 并重载/展示真实资产；详情显示 `media_id`、497 B、类型、SHA-256；图片预览区域显示实际生成的蓝色边框/蓝绿块 PNG（截图 26→28）。`GET /v1/media/{id}/content` **200**。
- 文本上传路径本轮只确认入口/既有种子文本资产渲染，未再次提交文本上传（见未覆盖）。

### 4.8 Profile 改名/改密（必须项 8）— 通过

- 显示名输入框改为 **Fourth Wave Owner**，保存：真实 `PATCH /v1/auth/profile` **200**。保存后 Profile 账户卡、头像首字母（L→F）、侧栏当前用户、Chat 侧栏立即显示新名字（截图 35→37、47）；reload 后 Profile/Home 仍显示新名字。未发现需重启的缓存。
- 密码流程（临时本地 fixture 的测试密码不写入报告）：
  1. 本地 owner 初始 `password_set=false`，表单只有新密码/确认；
  2. 提交缺大写字母的弱密码：客户端校验提示，**未发送** `POST /v1/auth/password`（截图 38→39）；
  3. 提交合法强密码：真实 `POST /v1/auth/password` **200**，UI 提示密码已设置且其他会话退出（截图 40）；
  4. 再次提交“错误当前密码 + 合法新密码”：真实 `POST /v1/auth/password` **400** `invalid_current_password`，UI 显示“当前密码不正确”（截图 41）；
  5. 退出后 LoginPage 仍显示“使用本机 owner 登录（免密码）”，点击发起 `POST /v1/auth/session` **200** 成功（截图 83→84）。使用新密码完成密码登录的形式化测试未做（未覆盖）。

### 4.9 Chat（必须项 9）— 大部分通过；暗色表格可读性失败

- Markdown：stub 返回 # 标题、粗体、斜体、链接、无序列表、rust 代码块、表格、原始 HTML `<b data-raw="html">…</b>`。页面真实渲染所有结构，原始 HTML 作为文本显示未执行（截图 47 暗色；84 浅色/English）；无 console.error。
- 失败回合：发送含 `[fail]` 的消息，stub 返回 HTTP 500 语义失败；页面显示内联“回复失败 / 重试回复”与用量 0/0（截图 48），并生成真实未读通知（截图 57）。
- 会话操作（Sidebar）：行内重命名 → 输入“Fourth Wave Chat”→保存，真实 `PATCH /v1/sessions/{id}` **200**，列表/页头更新（截图 51→52）；删除 Release Notes Draft → 确认后真实 `DELETE /v1/sessions/{id}` **204**，列表从 3 条变 2 条（截图 53→54）。reload 后服务端列表为 Fourth Wave Chat、Q4、Agent（被删项不存在），持久化成立。点 Q4 与重命名会话可切换消息区、页头（截图 55→56）。
- 运行中删除保护：在生成过程中（截图 49 显示“正在生成回复…”且“新对话”按钮禁用）点击当前会话垃圾桶，未出现确认条、未发送 DELETE；回合完成后可正常删除其他会话。由此验证“删除运行中会话被禁用”路径；无未预期请求。
- **失败**：暗色主题下 Markdown 表格正文行几乎不可读（白色表体 + 浅色字），见 §5 bug 2；浅色主题可用（截图 84）。

### 4.10 可选项（必须项 10）— 部分覆盖

- Settings 切换浅色 + English：两次真实 `PUT /v1/preferences` **200**；reload 后 `GET /v1/preferences` 返回 chiron-light/en-US，界面保持浅色/English（截图 77→81）。同一轮中浅色主题也提供了 Markdown 表格可读性的对照证据。
- 重复 auth 请求：初始加载与 reload 仍各并发发两次 `POST /v1/auth/session`（均 200），与基线观察一致；未修复，详见 findings。
- Settings 阿拉伯语名称仍为缺字方框（已知）；ar/RTL 未实际切换。Profile 改密后的本地 owner LoginPage 登录通过。

## 5. 发现（只报告证据，未改代码）

### 5.1 [新 · 中] Agent 新建会话在未刷新 Chat 中不可见，整页 reload 后才出现
- **复现（Chrome/Edge 均）**：Chat 先有 2 个会话（Fourth Wave Chat、Q4 Roadmap Review）→ Agents 运行成功（`POST /v1/agents/{id}/run` 200；结果面板显示新会话）→ 点击 Chat：侧栏仍 2 条、无 `GET /v1/sessions`（驱动观测计数 0；截图 63）；整页 reload → 再进 Chat，`GET /v1/sessions` 返回 3 条，新增“第四波验收代理”并已加载其消息（截图 71）。
- **证据**：Agent 运行响应 `sessionId`：Chrome `sess_db1d29cc4368f719ce1bb242fa8b5f6a`，Edge `sess_c35ed1783292c1433b20dd1cb4fdfda9`；新会话确已服务端持久化。截图 62/63/71。
- **影响**：用户按 Agent 提示回 Chat 会看不到刚创建的会话，误以为丢失；数据不丢但发现路径坏。建议 Agent 成功后失效 Chat session 列表缓存，或在进入 Chat 时重新拉取 JSON。

### 5.2 [新 · 中] 暗色主题下 Chat Markdown 表格正文不可读
- **复现**：暗色主题 Chat 发送普通消息，stub 返回 `| 名称 | 值 | ... | 行 A | 42 |`。表头为深色正常，正文行显示为默认白色背景，浅色正文文字几乎消失（Chrome/Edge 截图 47），`行 A / 42` 无法正常阅读；切换浅色主题后同一表格正文清晰可读（截图 84）。标题/粗体/斜体/链接/列表/代码块均正常，原始 HTML 安全转义。
- **可能原因（仅提示，未改源码）**：Markdown 样式仅给 table head 设置了 `bg(layer_2)` / cell foreground，table body/row 没有配套主题背景，留用了默认白色；建议给 table body/row 显式使用 `palette.bg.*` 与 `label.primary` 的组合。

### 5.3 [信息] Chrome 的 204 DELETE 被 CDP 记为 ERR_ABORTED（扩展自旧观察）
- Chrome 中 3 个 DELETE（`/v1/auth/session`、`/v1/sessions/{id}`、`/v1/models/providers/{id}`）均收到 **204** 响应，但 Network.loadingFailed 为 `ERR_ABORTED`；Edge 对应均为 finished。服务端日志已记录 204，功能与数据正确。旧基线仅退出登录见一次同类现象；新增 DELETE 端点表现一致，归为浏览器遥测差异而非功能 bug。

### 5.4 [已知 · 低] 重复初始 local bootstrap
- Chrome/Edge 首次加载与 reload 的 `POST /v1/auth/session` 均成对出现（约相隔 6 ms、均 200）；初始加载两次。其余 `GET /v1/auth/session` 为页面/导航会话检查。未修复，未造成错误；建议后续合并初始化 bootstrap。

### 5.5 [已知 · 低] Settings 阿拉伯语名称缺字
- 两浏览器 Settings 的 ar 选项名称仍显示方框（截图 15）；ar/RTL 未测。

## 6. 未覆盖 / 限制

1. Settings 的 `ar` 与 RTL 布局未实际切换测试。
2. Media 文本上传器本轮未再次提交（真实二进制 PNG 上传/预览已覆盖）。
3. 插件停用后的“模型实际发出禁用工具调用并被拒绝”未覆盖：已证明服务端 `/v1/plugins` 状态与发往模型的请求体都不再包含 read_file；stub 不产生 tool_calls。
4. 用新设置的密码完成一次密码登录未做；已验证改密成功/错误当前密码提示/改密后本地 owner bootstrap 入口仍可用。
5. 其他页面的次级 CRUD/筛选、Admin 改角色、真实外部 LLM/网络、Chrome/Edge 之外浏览器、性能与可访问性树未扩展（画布不暴露可访问性树，GUI 交互使用截图+原始 CDP 鼠标/键盘）。这些不改变本轮 must-pass 关键路径结论。

## 7. 清理与完整性

- 服务进程：Chrome CLI/stub（PIDs 25084 / 724）、Edge CLI/stub（25308 / 16632）已停止；检查无匹配 `chiron-dsh-fourth-wave` 的残留 CLI/stub/浏览器/启动器；相关端口 14226/14224/42427/42425 及探索轮 7162/7160 全部释放。
- 浏览器：每浏览器由驱动 `Browser.close` 关闭，exit code 0；临时 profile 已删；无残留 E2E browser profile。所有临时 profile、临时构建/运行目录 `%TEMP%\chiron-dsh-fourth-wave` 已删除。
- clean worktree：`git worktree remove --force C:\Users\athenavi\AppData\Local\Temp\chiron-dsh-fourth-wave\wt` 成功；`git worktree list` 仅剩主仓库与一个预先存在、无关的 prunable worktree，未触碰后者。
- 源码/提交：未修改任何应用源码；未 commit/checkout/stash/push；本任务只新增 `reports/dsh-visual-e2e-fourth-wave*` 4 个报告文件与 2 个浏览器证据目录（每目录 84 PNG + runtime-info + seed-result，共 172 文件）。
- 基线保留：`reports/dsh-visual-e2e.md`、`dsh-visual-e2e.json`、`-chrome.json`、`-edge.json`、`dsh-visual-e2e/`、`dsh-visual-e2e-wasm-clock-blocker*` 未被本任务写入/覆盖（git 对 tracked 基线路径无新增 diff）。并发的其他 owner 对主仓库源码/文档的修改不属于本任务，也未由本任务回退。
- 归档位置：`reports/dsh-visual-e2e-fourth-wave.json`（汇总，含断言矩阵/发现/清理）、`-chrome.json`/`-edge.json`（完整网络/响应体摘要/控制台/动作/截图哈希/45 项期望）、`reports/dsh-visual-e2e-fourth-wave/{chrome,edge}/`（84 张 PNG + runtime-info.json + seed-result.json）。

**总判定：第四波在 `5d8c655` 上功能可验收；没有阻断/启动 panic。存在 2 个需 UI owner 修复的新缺陷（Agent 新会话不即时出现在 Chat；暗色 Markdown 表格正文不可读），均已有两浏览器可复现证据。**
