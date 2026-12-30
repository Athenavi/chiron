# DSH 第三波全量 UI + LoginPage 本地 owner 登录：真实 Chrome/Edge E2E 验收报告（`f5699d3` 热修后）

- 日期：2026-12-30（Asia/Shanghai）；原始 CDP 时间约 UTC `11:24Z–11:52Z`。
- 被测提交：**`f5699d33f14afee6a524c7b60b1ff2fed329a12de0b473c6d6f6c5be252e4749`（`f5699d3`）**，分支 `gpui-kit`。它是
  `e98cc1c` + `ca7f142`（Home/Billing wasm 时钟改用 `js_sys::Date::now()`）+ `f5699d3`（Cargo.lock 补记 js-sys 一行）。
- 构建方式：主工作树当时已有其他 owner 的未提交第四波修改，**未从主树构建**。按 Lead 指示创建独立 clean detached worktree
  `C:\Users\athenavi\AppData\Local\Temp\chiron-e2e-hotfix-wt` 于 `f5699d3`，仅在该 worktree 构建 release
  wasm；主树应用源码未修改、未构建。构建用共享 `CARGO_TARGET_DIR=D:\desket\compare\chiron\rust\target`
  （仅共享构建缓存/target，源文件全部来自 worktree）。
- **结论：修复后验收通过，但发现 1 个已确认的跨页 UI 数据新鲜度 bug（Skills 页缓存不自动刷新）和 2 个低优先级观察/问题；不修改应用源码。
  ** 真实 Chrome 153 与 Edge 159 均完成登录、15 个导航页 + Chat 共 16 个目标的真实渲染与数据观察；wasm 时钟阻断已消除（0
  console.error、0 异常、0 HTTP 错误）。页面检查 **32/32 通过**，动作检查 **18/18 通过**，跨页刷新一致性检查 **0/2 通过（2 失败，见
  §6.1）**。
- 之前 `e98cc1c` 的启动 panic 阻断与空白证据已原样归档为 `reports/dsh-visual-e2e-wasm-clock-blocker.md` / `.json` 及
  `-wasm-clock-blocker-{chrome,edge}.json/.png`，未被覆盖。

## 1. 提交、独立 worktree 与构建产物

- 独立 worktree：`git worktree add --detach C:\Users\athenavi\AppData\Local\Temp\chiron-e2e-hotfix-wt f5699d3`（worktree
  HEAD `f5699d3`，构建时 `git status --porcelain` 为空）。
- 构建命令（在 worktree 的 `rust` 下、`CARGO_TARGET_DIR=D:\desket\compare\chiron\rust\target`）：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File crates\chiron-web\scripts\build-wasm.ps1 -BuildProfile release
```

- 退出码 **0**；脚本墙钟 **25.96s**；cargo `Finished release profile [optimized] target(s) in 21.38s`（带缓存增量；日志确认编译的是
  worktree 下的 `chiron-contract` / `chiron-client` / `chiron-ui` / `chiron-web` 等，产物写 worktree 的
  `rust\crates\chiron-web\dist`）。
- 构建产物（**只属于 `f5699d3` clean worktree**）：

| 文件                   |             字节 |         MiB | SHA-256                                                            |
|----------------------|---------------:|------------:|--------------------------------------------------------------------|
| `chiron_web_bg.wasm` |     28,951,511 |     27.6103 | `8a9f66d560ec3b3705d8b2374f7dd92f85ac3c1b9a5315eca55382f9cd84a168` |
| `chiron_web.js`      |        176,091 |      0.1679 | `84d7447435c3d48008baf141f87f75435d05998f2d9b5e5a9ca9048983100aa7` |
| `index.html`         |          4,089 |      0.0039 | `674ab73ea5523dfe8b04637070ce5d6454c846321dfe3f1ae9e908f086ae71b7` |
| **合计**               | **29,131,691** | **27.7821** |                                                                    |

- `chiron_web_bg.wasm` gzip-6：7,866,109 字节（7.5004 MiB）。JS 与 `e98cc1c` 构建同哈希；wasm 增加 136 字节（js-sys 时钟修复）；
  `index.html` 较上一构建增加 101 字节并改变。
- CLI：按 Lead 说明复用已有 `rust/target/debug/chiron-cli.exe`（18,520,064 字节，SHA-256
  `312f507d49ae56f6f04b26959b5cc035f48300b146a16f9344c2a5648594b0cc`，10:53Z 构建；
  `git diff e98cc1c..f5699d3 -- rust/crates/chiron-cli rust/crates/chiron-gateway` 为空，服务器代码未变）。
- 两次正式 `--web-dir` 均指向 hotfix worktree 的 `rust\crates\chiron-web\dist`（非主树旧 dist）。临时
  data、workspace、media、market、stub 仍各自独立，见 §2。

## 2. 夹具、服务、登录路径

### 2.1 隔离运行

每个浏览器独立一套（无共享数据/stub；未触外网或真实资产）：

| 项           | Chrome 正式运行                                                                                                                                               | Edge 正式运行                                       |
|-------------|-----------------------------------------------------------------------------------------------------------------------------------------------------------|-------------------------------------------------|
| 真实 CLI      | `127.0.0.1:17567`，PID 28708；`serve --data-dir <fresh> --bind 127.0.0.1:0 --web-dir <hotfix-worktree>/dist --workspace <fresh>`                            | `127.0.0.1:24292`，PID 7800；同构、独立 data/workspace |
| 独立 SSE stub | 端口 17565，PID 28552；`CHIRON_OPENAI_BASE_URL=http://127.0.0.1:17565/v1`                                                                                     | 端口 24289，PID 30908；独立 stub 与 base URL           |
| 环境变量        | `CHIRON_GATEWAY_MEDIA_ROOT`、`CHIRON_GATEWAY_MARKET_INDEX`、`CHIRON_OPENAI_API_KEY`（仅假 key）、`CHIRON_OPENAI_MODEL=chiron-e2e-model`、`CHIRON_OPENAI_BASE_URL` | 同构、独立路径/端口                                      |
| 资源          | 4 个示例工作区文件；Media 根空目录；Market 本地 JSON 3 条（1 个可安装 skill、1 个 agent、1 个 plugin）                                                                               | 独立副本                                            |

- 每个浏览器都通过真实网关 API 种下同样的数据：owner `Local`（`owner@chiron.local`，role owner，tenant 1）、3 个会话（成功回合
  126 字符 assistant + 42/18 tokens；失败回合触发 1 条未读 `turn_failed`；空会话 `Blank Draft`）、1 个知识库 + 2 篇文档、2
  条用户记忆、2 个技能（1 启用）、1 个 Agent Profile、1 个真实文本 Media 资产、2 个用户 + 1 条真实角色修改审计、Models 配置与
  Plugins 运行时清单。为 Admin 测试额外插入的第二用户仅写入隔离临时 SQLite，再经真实 `PATCH /v1/admin/users/{id}`
  修改角色并生成审计。
- 临时 stub 在本地 `POST /v1/chat/completions` 返回合法 SSE（thinking 50/33 字符两段、正文四段共 126 字符、finish/usage/
  `[DONE]`）；带 `[fail]` 的种子请求返回 500 产生真实失败通知。stub/CLI 日志均已核对不包含假 API key。种子数据与完整结果见
  `dsh-visual-e2e-{chrome,edge}.json` 的 `seed`/`browserRuns.*.seed` 与证据目录中的 `seed-result.json`。

### 2.2 实际登录路径与新 `login-local-owner` 入口

1. 全新临时库首次加载：真实浏览器自动向 `POST /v1/auth/session`（`{"mode":"local"}`）发起本地 owner bootstrap 并得到 200；随后
   `GET /v1/sessions`、`/v1/usage` 等正常加载，**直接进入 Home**（此时未显示 LoginPage，符合预期，不判失败）。
2. 完成其它页面后，进入 **Profile**，看到 owner 身份与「退出登录」，点击真实退出；Chrome 记录 `DELETE /v1/auth/session`
   204（CDP 同时有一个 `ERR_ABORTED` 遥测，见 §6.4），Edge 为 204 finished。两浏览器都真实切换到 **LoginPage**，截图为
   `21-login-page.png`：邮箱/口令登录表单下方明确显示 **「使用本机 owner 登录（免密码）」**（accessibility_id
   `login-local-owner`，按钮约位于页面中央 `(W/2,553)`）。
3. 用真实鼠标点击该按钮：两浏览器发出新的 `POST /v1/auth/session` 200，`GET /v1/sessions` 200，hydration 完成并自动进入
   Chat（对应当前空会话 `Blank Draft`），截图为 `22-chat-empty-after-login.png`。**新本地 owner 登录入口的可见性与点击成功路径均已验证
   **，未伪造认证、未注入 localStorage/JS 状态。随后在 Chat 中发送消息成功，进一步确认登录后的会话/SSE 正常（见 §5）。
4. CLI 未接线 `CHIRON_GATEWAY_LOCAL_BOOTSTRAP` 环境变量，因此“服务器禁用本地 bootstrap 后 LoginPage
   的错误路径”记为未覆盖项，不阻塞本轮；默认全新回环环境走自动 local bootstrap 直接进 Home。

## 3. 逐页验收结果（15 个导航页 + Chat）

- 两浏览器均按真实侧栏点击/滚动导航，等待页面真实 API 加载后截图；**未使用旧截图、未用 API 数据冒充 UI**。截图位于
  `reports/dsh-visual-e2e/chrome/` 与 `reports/dsh-visual-e2e/edge/`。
- 通过计数：**Chrome 16/16；Edge 16/16；合计 32/32**（每个导航目标在两浏览器均真实渲染）。批准的小缺陷和观察另列，不影响“页面可达且真实渲染”的计数。

| 页面        | 真实观察内容（两浏览器一致）                                                                                                                                       | Chrome    | Edge      | 证据截图（两目录同名）                                                                |
|-----------|------------------------------------------------------------------------------------------------------------------------------------------------------|-----------|-----------|----------------------------------------------------------------------------|
| Home      | 3 条真实最近会话；初始 Token 用量 2 回合 / 42 输入 / 18 输出；Chat 发送并重新加载后为 3 回合 / 84 输入 / 36 输出；欢迎名 Local；可新建会话。                                                      | 通过        | 通过        | `01-home.png`, `29-after-reload-prefs.png`                                 |
| Chat      | 本地 owner 登录后为空态（Blank Draft，无消息）；点击 composer、输入文本、Enter 后真实发送，出现用户气泡与助手 3 段无边框回复，底部 usage 42 输入 / 18 输出；SSE 与 turns 均 200。                           | 通过        | 通过        | `22-chat-empty-after-login.png`, `23-chat-typed.png`, `24-chat-reply.png`  |
| Workbench | 只读真实文件树：README.md 229 B 与 config/notes/src；点击 README.md 后 `/v1/workspace/file` 200，右侧显示真实文本内容；明确标注编辑/保存/搜索/Git/终端未开放。                                | 通过        | 通过        | `02-workbench.png`, `03-workbench-preview.png`                             |
| Knowledge | 1 个真实知识库「DSH 视觉验收知识库」、2 篇文档（109 B / 168 B）、来源/格式/标签；创建库、创建文档、关键词搜索控件；诚实说明仅关键词检索。                                                                     | 通过        | 通过        | `04-knowledge.png`                                                         |
| Memory    | 2 条真实用户域手动记忆（事实 + 偏好），标签/编辑/删除；说明仅手动记忆、关键词检索，非自动抽取。                                                                                                  | 通过        | 通过        | `05-memory.png`                                                            |
| Skills    | 首次 2 个技能（「发布检查清单」已启用、「视觉验收助手」未启用），真实指令/tags；从 Market 安装后返回出现旧列表，见 §6.1；手动刷新后显示 3 个（含 Code Review，默认未启用）。                                             | 通过（有 bug） | 通过（有 bug） | `06-skills.png`, `12-skills-after-install.png`, `12b-skills-refreshed.png` |
| Agents    | 1 个真实 Agent Profile「视觉验收代理」已启用，模型引用 `chiron-e2e-model`，工具 `list_files, read_file`；新建/搜索/启停/编辑/删除；说明模型/工具仅保存、不改变当前运行配置。                               | 通过        | 通过        | `07-agents.png`                                                            |
| Models    | 真实 Provider 配置（OpenAI-compatible、OpenAI Chat Completions、`chiron-e2e-model`、凭据已配置、endpoint origin 本机 stub）；点击「测试连接」真实探活成功。                           | 通过        | 通过        | `16-models.png`, `17-models-probe.png`                                     |
| Market    | 3 条本地 JSON 目录（Code Review 可安装 Skill；Release Helper Agent；Markdown Lint 插件）；Code Review 详情含版本/校验和/指令；点击「安装到 Skills」真实 201 并显示成功态；远程/插件/Agent 安装明确未实现。 | 通过        | 通过        | `09-market.png`, `10-market-detail.png`, `11-market-installed.png`         |
| Plugins   | 真实只读运行时清单：3 个工具（`list_files`/`read_file`/`write_file`）及详细描述、Provider 区；显著提示 MCP/插件安装/OAuth 等尚未实现。                                                    | 通过        | 通过        | `08-plugins.png`                                                           |
| Media     | 初始真实列表 1 个 `text/plain` 资产 `e2e-welcome.txt` 58 B；UI 填文件名 `browser-upload.txt` + 文本并点击「上传文本资产」真实 POST 201，出现成功提示和资产 id，列表更新为 2/2；附详情/删除与未实现说明。       | 通过        | 通过        | `13-media.png`, `14-media-form.png`, `15-media-uploaded.png`               |
| Billing   | 真实 usage 聚合：2 回合、42 输入、18 输出、0 缺 token 回合，按 UTC 日 2026-12-30 分桶；明确「未配置计费价格」，不显示金额/预算。                                                                | 通过        | 通过        | `19-billing.png`                                                           |
| Profile   | 真实 owner 身份：Local、owner@chiron.local、role owner、tenant 1、账号 id；显示账号状态与真实「退出登录」按钮；只读显示深色/简体中文偏好。                                                      | 通过        | 通过        | `20-profile.png`                                                           |
| Settings  | 默认深色 + 简体中文；点击浅色与 English 后真实保存，界面切换为浅色 + 英文并显示「偏好设置已保存」；刷新后仍为浅色 + en-US。语言卡片的阿拉伯语名称显示缺字方框，见 §6.2。                                                   | 通过（有视觉问题） | 通过（有视觉问题） | `27-settings.png`, `28-settings-light-en.png`                              |
| Admin     | owner 可见；Users 真实 2 用户（QA Analyst/Admin、Local/Owner）+ 搜索/改角色按钮；Audit 真实 1 条 `admin.user.role_updated`（member → admin）；明确指出 Monitor/Queue/... 等未实现。   | 通过        | 通过        | `25-admin-users.png`, `26-admin-audit.png`                                 |

- 补充的登录页（非 16 导航目标，但为本轮重点）：`21-login-page.png` 显示本地 owner 按钮；点击后
  `22-chat-empty-after-login.png` 进入 Chat，登录通过。
- 备注：Agents 页标题/部分按钮使用英文 “Agents / 新建 Agent”，而侧栏为中文「代理」；这是现有产品命名，不按缺陷计数。

## 4. 真实动作验收（9 项/浏览器，共 18/18 通过）

| 动作                | 操作                                                               | 真实网络/结果                                                                                                                             | Chrome | Edge   |
|-------------------|------------------------------------------------------------------|-------------------------------------------------------------------------------------------------------------------------------------|--------|--------|
| 本地 owner 登录入口     | Profile 退出登录 → LoginPage 点击「使用本机 owner 登录（免密码）」                  | `DELETE /v1/auth/session` 204 → `POST /v1/auth/session` 200 → sessions/messages 200 → 进入 Chat                                       | 通过     | 通过     |
| Settings 主题/语言持久化 | 点击浅色，再点击 English；保存后 reload                                      | `PUT /v1/preferences` 200 ×2（light/zh-CN → light/en-US）；reload 后 GET 200 仍 light/en-US；视觉浅色 + 英文 Home                               | 通过     | 通过     |
| Admin Users/Audit | 打开 Admin，再点击 Audit 标签                                            | GET `/v1/admin/users` 200（2 项）；GET `/v1/admin/audit` 200（1 条）                                                                       | 通过     | 通过     |
| Plugins 运行时清单     | 点击侧栏 Plugins 并等待加载                                               | GET `/v1/plugins` 200，渲染 3 工具 + Provider                                                                                            | 通过     | 通过     |
| Workbench 文件树/预览  | 点击侧栏 Workbench，再点击 README.md                                     | GET `/v1/workspace/tree` 200、`/v1/workspace/file` 200，229 B 文本预览出现                                                                  | 通过     | 通过     |
| Media 列表/真实文本上传   | 填文件名 + 文本，点击「上传文本资产」                                             | GET `/v1/media`（1 项）→ POST `/v1/media` 201 → GET 列表 2 项；成功提示与截图可见                                                                   | 通过     | 通过     |
| Market 本地目录/安装    | 点击列表 info 图标打开详情 → 「安装到 Skills」                                  | GET `/v1/market/catalog` 200（3 项）→ POST install 201 → 成功提示                                                                          | 通过     | 通过     |
| Chat 空态/发送        | 登录后空白会话，点击 composer，输入 `Hello from the DSH browser E2E.`，按 Enter | POST messages 201；GET `/v1/events` 200 `text/event-stream`（8 次 data 事件 / 1,503 字节）；POST turns 200（598 字节响应）；3 段助手回复与 42/18 usage 显示 | 通过     | 通过     |
| Models 真实探活       | 点击「测试连接」                                                         | POST `/v1/models/probe` 200，页面显示连接正常（Chrome 2 ms / Edge 8 ms）及“已收到上游真实响应”                                                           | 通过     | 通过     |
| **跨页刷新一致性（缺陷检查）** | 先访问 Skills；Market 安装后再点侧栏 Skills                                 | 见 §6.1：未自动刷新；两浏览器失败                                                                                                                 | **失败** | **失败** |

## 5. 发现与问题（不修改应用源码）

### 5.1 [已确认 · 中优先级] Skills 页面在 Market 安装 Skill 后返回仍显示旧列表，须手动刷新

- **精确复现步骤**：
    1. 打开 Skills 页：真实 GET `/v1/skills` 200，2 条（发布检查清单、视觉验收助手）。截图 `06-skills.png`。
    2. 打开 Market → 点击 Code Review 的 info → 点击「安装到 Skills」：POST `/v1/market/items/code-review/install` **201**
       ，弹窗显示「已安装到 Skills / Code Review」（`11-market-installed.png`）。
    3. 关闭弹窗，点击侧栏「技能」返回 Skills：页面仍为「共: 2」，未发出任何新的 GET `/v1/skills`；新截图
       `12-skills-after-install.png` 与安装前的 `06-skills.png` **逐字节相同**（Chrome SHA-256 `9c095767…`、Edge
       `694df838…` 相同）。这直接违背 Market 成功提示“请到 Skills 页面检查并启用”。
    4. 点击 Skills 列表右上角的刷新按钮后：才发出第二次 GET `/v1/skills` 200（`itemCount=3`），页面出现 **Code Review**
       （默认「未启用」），截图 `12b-skills-refreshed.png`。
- **影响**：跨页数据新鲜度 bug，用户在 Market 完成真实安装后按引导进入 Skills
  看不到新技能，误以为安装失败，必须手动刷新（或重新加载页面）才能看到；后端安装与权限都正确。
- **证据**：两浏览器各自 `result.json` 中 `responseBodies` 的 `/v1/skills` 只有 2 次（首次 2 条、手工刷新后 3 条），安装与返回
  Skills 之间无 `/v1/skills` 请求；截图哈希对比见 `dsh-visual-e2e.json → findings[0]`。截图：
  `dsh-visual-e2e/{chrome,edge}/06-skills.png`、`12-skills-after-install.png`、`12b-skills-refreshed.png`。
- **建议**：`chiron-ui` 页面宿主在切换回已缓存页面时触发刷新/失效（或让 Skills 页在可见时重载；Market 安装成功后通知 Skills
  缓存失效）。本轮未改代码。

### 5.2 [低优先级 · 视觉] Settings 的阿拉伯语语言名称显示为缺字方框

- 步骤：打开 Settings（初始深色/中文，或切到浅色/英文后），查看语言区域第三张 `ar` 卡片。
- 实际：两浏览器、两种主题下均显示“□□□□□□ / ar”（阿拉伯语名称字形缺失）；下方 `ar` 可读，页面其余中文/英文正常。未点击切换到
  `ar`，因此 RTL 布局与切换本身未测试。
- 证据：`dsh-visual-e2e/{chrome,edge}/27-settings.png`、`28-settings-light-en.png`。可能与 Web 端 fallback
  字体不含阿拉伯字形有关，属视觉重构门槛内待处理项，不阻塞 16 页功能验收。

### 5.3 [低优先级 · 冗余调用观察] 首次加载和每次 reload 并发两次本地 owner bootstrap

- 现象：两浏览器首次进入页面以及偏好保存后 reload 时，都会在几毫秒内发出 **两次** `POST /v1/auth/session`（均 200）；从
  LoginPage 点击本地 owner 登录时只有一次 POST。
- 证据：Chrome 初始 POST 200 在 `11:48:59.098Z` 与 `.101Z`，正文列表首两行；Edge 初始 `.987Z` 与 `.990Z`；reload
  同样各两次。两次均成功、未造成可见故障。
- 可能原因（仅源码静态线索）：HomePage 的 `ClientHomeDataSource::resolve_user` 与 Chat `hydrate` 在无令牌时各自调用
  `bootstrap_local()`；两处并发。建议后续合并为单次 hydration/bootstrap 或使 Home 复用同一 user
  解析结果，避免额外令牌签发与请求。未在代码中修改或进一步运行时注入验证。

### 5.4 [信息 · 网络遥测] Chrome 的退出登录 DELETE 在 204 后被 CDP 标成 `ERR_ABORTED`

- Chrome 正式运行：`DELETE /v1/auth/session` 状态 **204**（服务端已处理），同时 `Network.loadingFailed` 记录
  `net::ERR_ABORTED`（canceled=true）。Edge 相同请求为 204 finished。两浏览器随后都实际进入 LoginPage，并成功用本地 owner
  按钮重新登录。按浏览器/客户端 fetch 遥测差异记录，不是阻断；报告中不把它算失败，但保留原始 `loadingFailures`。

### 5.5 已修复的上轮阻断（回顾）

`e98cc1c` 上 `HomePage::start_refresh` 调用 `SystemTime::now()` 造成 wasm panic（Chrome/Edge 空白 canvas，0/32 页），已由
`ca7f142` 的 `js_sys::Date::now()` 修复；本轮 `f5699d3` 真实 Chrome/Edge 启动后 0 panic、Home
及全部页面正常。旧阻断原始报告/JSON/空白截图已保存在 `dsh-visual-e2e-wasm-clock-blocker*`，可供对照。

## 6. Console / 异常 / 网络 / 存储统计

| 检查项                                     | Chrome 153（1418×802）                                              | Edge 159（1410×805）          |
|-----------------------------------------|-------------------------------------------------------------------|-----------------------------|
| console 事件                              | 18（8 info + 10 warning）                                           | 同左                          |
| `console.error`                         | **0**                                                             | **0**                       |
| `Runtime.exceptionThrown`               | **0**                                                             | **0**                       |
| window error / unhandledrejection（hook） | **0 / 0**                                                         | **0 / 0**                   |
| `Log.entryAdded`                        | 2 条 warning（powerPreference，每次加载 1 条），0 error                     | 同左                          |
| HTTP 404 / 其他 4xx/5xx                   | **0 / 0**                                                         | **0 / 0**                   |
| `Network.loadingFailed`                 | 2，均为预期/遥测：DELETE logout（204 后 canceled）、GET events（turns 完成后主动取消） | 1：GET events（turns 完成后主动取消） |
| 非预期 loadingFailed                       | 0                                                                 | 0                           |
| 浏览器发出的请求总数                              | 57                                                                | 57                          |
| 抓取到响应体的 API 响应                          | 38                                                                | 38                          |
| localStorage / sessionStorage keys      | `[]` / `[]`                                                       | `[]` / `[]`                 |
| document.cookie                         | 空（长度 0）                                                           | 空（长度 0）                     |

- 18 条 console 来自 2 次页面加载（首次 + 偏好后的 reload）：每次 4 info（wasm 启动、同源 client、WebGPU 初始化、图形成功）+ 5
  warning（既有 mono 字体缺失）；`Log.entryAdded` 仅 Windows `powerPreference` warning。无 panic、无 `RefCell` 错误。
- 主要真实请求/响应（两浏览器一致）：`GET /`、JS、wasm 200；`POST /v1/auth/session` 200；`GET /v1/sessions` 200；`GET /v1/usage`
  200；`GET /v1/preferences` 200（初始 dark/zh-CN，reload 后 light/en-US）；`PUT /v1/preferences` 200 ×2；
  `GET /v1/workspace/tree` 与 `/file` 200；`GET /v1/knowledge/bases` 与 `/documents` 200；`GET /v1/memories` 200；
  `GET /v1/skills` 200 ×2（2→3 项，见 bug）；`GET /v1/agents`、`/v1/plugins`、`/v1/market/catalog`、`/v1/models`、
  `/v1/notifications`、`/v1/admin/users`、`/v1/admin/audit` 200；`POST /v1/market/items/code-review/install` 201；
  `GET /v1/media` 200（1→2 项）、`POST /v1/media` 201；`POST /v1/models/probe` 200；`DELETE /v1/auth/session` 204；Chat
  `POST messages` 201、`GET /v1/events` 200 `text/event-stream`（8 data 事件 / 1,503 B，turns 完成后取消）、`POST turns`
  200（598 B）。
- SSE 与 turns 时间顺序：两浏览器均先 `GET /v1/events` 200，随后收到流式数据，`POST /v1/events`（Chrome 11:49:35.016Z / Edge
  11:51:50.355Z）在 turns 响应（Chrome 11:49:35.341Z / Edge 11:51:50.680Z）之前数毫秒到数百毫秒内持续收到数据；turns
  返回后客户端关闭事件流。Chat 最终回复完整显示并更新 usage。完整请求/响应体摘要见各浏览器 JSON。
- 未执行 token 专项全量泄漏审计（上轮已做）；本轮探针确认 localStorage/sessionStorage 为空、cookie 长度 0，auth 响应体未被脚本落盘（
  `shouldCaptureBody` 排除 `/v1/auth/session`），CLI/stub 日志已扫描不含假 key。

## 7. 计数汇总

| 维度                                        | 结果                                                                                                 |
|-------------------------------------------|----------------------------------------------------------------------------------------------------|
| 构建 release wasm（clean worktree `f5699d3`） | 退出 0；25.96s                                                                                        |
| 页面检查（15 导航页 + Chat，Chrome + Edge）         | **32 / 32 通过**（每浏览器 16/16）                                                                         |
| 真实动作检查（9 项 × 2 浏览器）                       | **18 / 18 通过**                                                                                     |
| 跨页刷新一致性（Market 安装 → 已加载 Skills）           | **0 / 2 通过，2 失败**（确认 UI bug §6.1）                                                                  |
| console.error / 异常 / HTTP 错误 / 非预期网络失败    | 全部 **0**（两浏览器）                                                                                     |
| 预期 loadingFailed                          | Chrome 2（logout telemetry + SSE 正常关闭）；Edge 1（SSE 正常关闭）                                             |
| 登录验证                                      | 自动 local bootstrap 进 Home ✓；Profile 退出 → LoginPage 本地 owner 按钮可见 + 点击成功 → hydration 到 Chat ✓（两浏览器） |
| 旧 wasm 时钟阻断                               | 已修复，不再复现                                                                                           |

## 8. 未覆盖项与风险

- 未切换 `ar`，未验证 RTL 布局/持久化；未验证其他主题（仅 Chiron Dark/Light）与 `prefers-reduced-motion`、高 DPI、窄视口/移动端。
- 未验证功能动作：Knowledge 新建/搜索/编辑、Memory 新建/编辑/删除/purge、Skills 新建/搜索/启停/删除（仅验证列表与手动刷新、Market
  安装后默认未启用态）、Agents 新建/启停/编辑/删除、Plugins 刷新按钮、Notifications 标已读/全部已读/未读筛选、Billing
  范围切换/自定义分桶下钻、Media 详情/删除、Settings/Profile 账号编辑（未实现）、Admin 搜索/角色按钮点击（仅真实加载并在种子阶段通过
  API 改角色；UI 改角色未点）、Market 搜索/类型筛选、Models 刷新、Workbench 其余文件预览/只读限制提示。
- Chat 未覆盖历史工具卡/审批/取消/失败重试/断流恢复；stub 延迟仅 35ms，未逐帧捕获流式中间态（只验证了空态、输入态、最终 SSE
  聚合回复与 usage）；未验证多会话切换、新建会话、重命名/删除/分页、Markdown/附件。
- 未验证失败/无权限/离线错误态 UI；未做跨用户/租户隔离的浏览器访问；未验证 404/403 页面提示。
- 未验证 Chrome/Edge 以外的 Firefox/Safari/WebKit、macOS/Linux、真实桌面窗口/IME、长时运行/内存/性能基准。
- 未重跑全 workspace 1177 项测试或全量 clippy/fmt；Lead 报告这些已通过，热修轮仅 owner 定向重跑 Home 17 / Billing 20（本
  agent 未复跑单测，只做构建与真实浏览器验收）。
- Linux/其它 GPU driver 上的 Web 字体回退可能不同，§6.2 阿拉伯语方框在当前 Windows Chrome/Edge 已确认；修复需另行验证。

## 9. 清理状态

- 四个临时服务进程（Chrome CLI 28708、Chrome stub 28552、Edge CLI 7800、Edge stub 30908）已停止；端口 `17567`、`17565`、`24292`、
  `24289` 已释放。临时浏览器均由 CDP `Browser.close` 关闭（exit 0，`profileRemoved=true`）；无残留 E2E
  Chrome/Edge/Node/Python/CLI 进程；无遗留 `chiron-dsh-e2e-profile-*` 目录。
- 独立 clean worktree `C:\Users\athenavi\AppData\Local\Temp\chiron-e2e-hotfix-wt` 已用 `git worktree remove --force` 移除；
  `C:\Users\athenavi\AppData\Local\Temp\chiron-dsh-visual-e2e` 临时脚本、stub、夹具、日志、原始结果在证据复制后已删除（worktree/目录均为临时，未入库）。
- 未修改主工作树任何应用源码；主工作树中其他 owner 的第四波未提交修改未被本任务触碰；未 commit/checkout/stash；`dist/`
  仍为忽略构建产物。
- 历史临时目录（如 `chiron-wasm-smoke`）不在本轮清理范围。

## 10. 证据文件

| 文件/目录                                                                   | 说明                                                                                             |
|-------------------------------------------------------------------------|------------------------------------------------------------------------------------------------|
| `reports/dsh-visual-e2e.md`                                             | 本报告                                                                                            |
| `reports/dsh-visual-e2e.json`                                           | 合并最终 JSON（70 KB；构建哈希、两浏览器运行摘要、16 页/9 动作矩阵、bug 证据、清理、全部截图 SHA-256）                              |
| `reports/dsh-visual-e2e-chrome.json`                                    | Chrome 153 完整 CDP 结果（112 KB；console/log/exception、57 请求、38 响应体摘要与预览、Probe、30 截图元数据、35 actions） |
| `reports/dsh-visual-e2e-edge.json`                                      | Edge 159 完整 CDP 结果（112 KB；同构）                                                                  |
| `reports/dsh-visual-e2e/chrome/`                                        | 30 张 Chrome 截图（1418×802）+ `runtime-info.json` + `seed-result.json`                             |
| `reports/dsh-visual-e2e/edge/`                                          | 30 张 Edge 截图（1410×805）+ `runtime-info.json` + `seed-result.json`                               |
| `reports/dsh-visual-e2e-wasm-clock-blocker.md` / `.json`                | 之前 `e98cc1c` 启动 panic 阻断报告/摘要（保留）                                                              |
| `reports/dsh-visual-e2e-wasm-clock-blocker-{chrome,edge}.json` / `.png` | 之前阻断的完整 CDP JSON 与空白截图（保留）                                                                     |

- 本轮 60 张截图均为 `f5699d3` 正式运行的 `Page.captureScreenshot` 原始输出，名称按操作编号：`01-home`、`02-workbench`、
  `03-workbench-preview`、`04-knowledge`、`05-memory`、`06-skills`、`07-agents`、`08-plugins`、`09-market`、`10-market-detail`、
  `11-market-installed`、`12-skills-after-install`、`12b-skills-refreshed`、`13-media`、`14-media-form`、`15-media-uploaded`、
  `16-models`、`17-models-probe`、`18-notifications`、`19-billing`、`20-profile`、`22-chat-empty-after-login`、
  `21-login-page`、`23-chat-typed`、`24-chat-reply`、`25-admin-users`、`26-admin-audit`、`27-settings`、
  `28-settings-light-en`、`29-after-reload-prefs`。完整大小/SHA-256 见 `dsh-visual-e2e.json → browserRuns.*.screenshots`。

## 11. 最终判定

`f5699d3`（= `ca7f142` wasm 时钟修复 + Cargo.lock）修复了此前阻断，并在两个真实浏览器上完成了 15 个导航页 + Chat
的渲染验收（32/32），真实登录（自动 local bootstrap 与 LoginPage `login-local-owner` 点击）、设置持久化、Admin
Users/Audit、Plugins、Workbench 文件预览、Media 文本上传、Market 本地目录/安装、Chat 发送与 SSE 回复、Models 探活均通过（18/18）。
**仍有一项需后续 UI owner 修复的已确认 bug：已经加载过的 Skills 页面在 Market 成功安装 Skill 后返回不会自动刷新，必须手动刷新（两浏览器均复现）。
** 另有 Settings 阿拉伯语卡片缺字（低）、重复本地 bootstrap POST（低）、Chrome logout DELETE 的 CDP abort
遥测（信息）；均未修改源码。完整逐页/逐动作证据与清理结果见上。
