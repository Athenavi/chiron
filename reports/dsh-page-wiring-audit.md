# DSH 全量页面真实实现与接线审计

日期：2026-12-30 · 分支：`gpui-kit` · HEAD：`84a19a9` · 审计方式：只读源码/契约盘点，未运行 cargo、构建或真实窗口。

范围：`NAV_ITEMS` 的 16 个页面（以 `rust/crates/chiron-ui/src/shell.rs:35-52` 为准），以及为判断缺口必须查看的 Chat 状态机、client、gateway、store、engine、`contracts/` 与旧栈对应页面/API。DSH 参考为只读克隆 `D:\desket\compare\deepseek-harness`（`c66d0951`）。

## 0. 结论摘要

- **16 页中 0 页可宣称“真实实现并完整接线”已完成。**
  - `Chat`：主链路最真实，但仍是纯文本、无登录入口、会话管理/模型/附件等不完整，且被现有设计 token 与旧壳布局包裹，尚未达到 DSH 目标。
  - `Home`、`Settings`：各有一小块真实交互（最近会话；内存内主题/语言切换），其余缺失。
  - `Workbench` + 其余 12 页：占位/骨架。
- **UI 侧只有 4 个页面函数**：`home_page`、`chat_page`、`workbench_page`、`settings_page`；`main_area` 对其它 12 个 `Msg` 一律走 `empty_page`（`shell.rs:2936-2945`）。`Workbench` 的“内容”只是骨架条 + `PagePreview`（`shell.rs:2766-2818`）。
- **后端真实面很窄**：gateway 当前只有约 14 个方法+路径组合（`router.rs:119-149`）；`ChironClient` 只有 15 个异步方法 + `is_authenticated`（`client.rs:140-300`）；SQLite 只有 `sessions/messages/turns/run_events/users/auth_tokens/settings` 7 张表（`schema.sql:5,17,31,47`、`schema_v2.sql:7,28,44`）。旧栈契约快照有 522 条 HTTP 路由、197 条前端 API 路径（`contracts/contract-index.json:2-7`）。
- **现有真实动作只覆盖 Chat 主链**：认证/会话、消息、回合、审批、取消、会话级 SSE、token 用量（仅内存）。没有知识库、记忆、技能、Agent Profile、MCP 插件、市场、媒体、通知、计费、模型目录、用户设置或 Admin API。
- **最快能变真的不是重页面，而是横切缺口**：登录 UI + 偏好持久化 + 会话重命名/删除/分页 + 角色门禁。它们当前缺失会把“切了主题/语言但重启即失效”“未登录只显示重试”“Admin 对所有人可见”等问题留给后续页面。
- 本报告中的“最小真实动作集”只包含能经真实数据/网络/存储验证的动作；后端尚不存在的动作宁可显示明确的错误/禁用态，也不做本地假成功。

## 1. 判定口径

缺口用四类标记，页面逐项强制区分：

- **A｜已有后端可接**：已有 Rust HTTP/client/store/engine/trait 能力，只差前端状态、UI、路由注册或调用。
- **B｜需新增后端**：需要新的领域模型、表、gateway 路由、client 方法、engine/provider/执行器。
- **C｜旧栈有契约/功能，Rust 未实现**：旧 Go/Python/Vue 或 `contracts/` 已有语义，可作为需求与数据形状参考，但 Rust 尚无实现。
- **D｜无对应需求/应删除或不应恢复**：旧栈重复入口、SaaS 残留、与该部署形态无关的面板，或不应被当作真实数据的演示内容。

当前状态口径：

- **真实**：UI 动作 → client → gateway → store/engine → 可见结果，失败有真实错误。
- **部分**：至少一段真实链路存在，但页面目标动作/数据未完整。
- **占位/骨架**：只渲染结构或文案，没有可验证的真实业务动作。

“可用”不包括单元测试里的 `FakeClient`（如 `chat.rs:2335-2415`、`shell.rs:3276-3343`）；测试 fake 只能证明状态机逻辑，不能证明页面已接线。

## 2. 横切现状与能力边界

### 2.1 UI 壳层

- `AppShell` 状态包含 `client: Option<Arc<dyn ChironClient>>`、`chat: ChatState`、审批编辑输入、SSE 任务等（`shell.rs:141-163`）；无 client 时用 `AppShell::new` 的静态路径，不发出任何请求（`shell.rs:205-217`）。
- 导航栏是平铺的 `NAV_ITEMS` 按钮，无分组/折叠/rail；当前选中项只保存在内存（`shell.rs:965-1021`）。没有任何基于 `AuthUser.role` 的导航门禁。
- `Settings` 的主题与语言按钮只调用 `set_theme`/`set_lang`（`shell.rs:2822-2912`、`220-247`），没有写 store、config 或浏览器存储。
- 命令面板只过滤 16 个导航项（`shell.rs:309-335`），不包含“新会话/切模型/切主题/新窗口/工作台面板”等真正命令。
- 根级键盘处理只在命令面板打开时处理 Esc/Enter/Up/Down/文本（`shell.rs:761-819`）。导航项/主题选项/语言按钮是带 `role(Button)`、`tab_index(0)`、`on_click` 的 `div`（如 `shell.rs:976-999`、`2832-2857`），未见 Enter/Space 激活处理；真实窗口键盘验收前不得宣称满足 DSH 键盘/无障碍门槛。
- 所有页面外层仍是旧 `theme`（`shell.rs:2946-2962`），未形成 DSH `AppFrame`/分栏/Header；当前 UI 不是“换皮完成”。

### 2.2 Client 能力

`ChironClient` 全部真实异步方法（`client.rs:140-300`）：

`bootstrap_local`、`login`、`current_session`、`logout`、`list_sessions`、`create_session`、`get_session`、`delete_session`、`list_messages`、`send_message`、`run_turn`、`cancel_turn`、`respond_approval`、`subscribe_events`、`subscribe_events_for_session`；另有本地 `is_authenticated`。

- 只有消息 DTO 和回合 DTO；没有通用 HTTP 透传，没有模型、知识、记忆、市场、媒体、通知、用户、管理员 API。
- native 是 reqwest；wasm 是 fetch + ReadableStream，二者同 trait（`lib.rs:1-57`、`wasm.rs`）。新增接口必须同时改 trait、`http.rs`、`wasm.rs`、`protocol.rs` 与测试。
- `chiron-client/Cargo.toml` 的 reqwest features 只有 `rustls-tls-native-roots`，wasm `web-sys` features 也没有 `Blob/File/FormData/URL`（`Cargo.toml:17-43`）。**上传/下载不是“加一个按钮”**，需要先扩展两端的 multipart/blob 能力。
- UI 只用到了上述方法的一部分；`.login(`、`.logout(`、`delete_session(` 在 `chiron-ui` 中除测试 fake 外无调用（全目录检索 `shell.rs/chat.rs`）。当 `bootstrap_local` 返回 401 时，Chat 只展示失败与重试（`chat.rs:1875-1905`），**没有密码登录表单**，Web/团队模式实际上进不去。
- `list_sessions` 只取第一页固定 100 条（`chat.rs:44,1896-1919`），没有“加载更多”、搜索或批量管理；`SessionStore` trait 已有 `rename`（`gateway/session.rs:310`），但 gateway 没暴露重命名路由，store 也已有 `rename_session`/`archive_session`（`store.rs:390,468`）。

### 2.3 Gateway 能力

router 只注册了健康检查、auth、sessions/messages、turns、approvals、cancel、events（`router.rs:101-159`）。所有会话/消息资源按 `AuthUser.user_id + tenant_id` 隔离并做最小 RBAC（`lib.rs:3-33`；`rbac.rs:14-76`）。`rbac` 定义了 `admin:read/admin:write/users:manage/audit:read/...`（`rbac.rs:12-53`），但**当前没有任何 admin 路由使用这些权限**。

- 已有真实 RBAC 可复用；缺的是路由与数据。
- `rename` 在 `SessionStore` 有 trait 方法（`session.rs:308-312`）但无 HTTP 路由；这是“后端已有实现、只差暴露”的典型。
- 当前无审计、配额、通知、分享、媒体、上传、知识/记忆/技能/Agent/插件/市场/模型/价格路由。

### 2.4 Store 能力

表：`sessions`（`schema.sql:5`）、`messages`（17）、`turns`（31）、`run_events`（47）、`users`（`schema_v2.sql:7`）、`auth_tokens`（28）、`settings`（44）。

可复用方法（`store.rs`）：

- 会话：`create_session`、`get_session`、`get_session_scoped`、`list_sessions`、`list_sessions_scoped`、`rename_session`、`archive_session`、`delete_session`、`touch_session`（`store.rs:176-524`）。
- 消息/回合/事件：`append_message_for`、`list_messages_for`、`create_turn_for`、`finish_turn_for`、`list_turns_for`、`list_events_after_for`（`store.rs:598-1105`）。
- 用户：`create_user`、`get_user`、`find_user_by_identifier/email`、`list_users`、`update_user`、`delete_user`（`store.rs:1107-1345`）；`settings`：`get_setting/set_setting/delete_setting/list_settings`（1428-1478）。
- 没有：Project/Workbench、Knowledge、Memory、Skill、Agent、Plugin、Market、Media、Notification、Billing/usage 聚合、Model/Provider、API Key、Audit、Share、Persona、Onboarding 等表。
- `settings` 是全局 key/value，没有 `user_id/tenant_id/scope`（`schema_v2.sql:44-52`），不能直接当“每用户偏好”用。

### 2.5 Engine 能力

- Provider：只有 `MockProvider` 与 OpenAI-compatible Chat Completions 流式实现（`provider.rs:1-80`、`openai.rs:1-20`）。不支持 Anthropic/OpenAI Responses/其它协议（`openai.rs:18-20`），无模型目录/连通性测试/嵌入 API。
- 工具：`Tool`/`ToolRegistry`（`tool.rs:42-112`）；工作区仅 `list_files`/`read_file`/`write_file`，仅 `write_file` 需要审批（`workspace.rs:388-410`），有路径/size 守卫（`workspace.rs:29-42,78-136,349-410`）。
- 回合：`AgentRuntime` 支持流式思考/文本、工具/审批/取消/终态（`lib.rs:22-29`、`runtime.rs`）；gateway 每回合用 `agent.tools()` 构造 runtime（`agent.rs:719-723`），即**工具集是 AgentService 全局的**，不是按会话/Agent/技能/插件动态选择。`with_tools` 一次注入（`agent.rs:175-178`）。
- 没有：知识管线/嵌入/检索、记忆抽取与向量存储、技能加载、Agent Profile 执行、MCP 工具适配、市场安装、媒体处理、Git/终端/检查点/项目搜索、模型/Provider 工厂、用量聚合/价格、通知产生器。

### 2.6 契约快照的使用边界

- `contracts/http-routes.json` 522 条、`frontend-api-paths.json` 197 条、`sse-families.json` 7 族（`contract-index.json:2-7`）是旧栈导航/需求参考，不是已实现声明。
- 前端路径快照只扫 `frontend-vue/src/api/**/*.ts`（`contract-index.json:9-13`）；旧视图直接 `api.get` 的路径不在其中，例如 `BillingView.vue:533` 的 `/v1/billing/usage`、`SkillsView.vue:97` 的 `/v1/graphs` 都不在 `frontend-api-paths.json` 中。做 parity 必须同时看旧路由源码与视图，不能只按快照“补齐”。
- 新栈已明确用 `/v1/sessions` + `/v1/sessions/{id}/turns`（`lib.rs:8-33`、`client.rs:169-261`）取代旧 `/v1/conversations` + `/v1/agent/submit`（旧 `routes_conversation.go:20-31`、`routes_agent.go:301-312`）。后续不得为“兼容”重新长出两套重复 API。

## 3. 页面逐项审计

### 3.1 Home

- **当前实现**：`home_page`（`shell.rs:1056-1079`）显示概览小标题、3 个跳转 tile（Chat/Workbench/Settings）、以及最多 3 条最近会话（`home_recent_sessions`，1082-1176）。最近会话只在“注入 client 且 `ChatState` 已 Ready”时出现（1083-1085）；否则整块不渲染。无用量、健康、模型分布、项目、Quick Ask。
- **DSH 目标视觉**：DSH 没有 1:1 仪表盘页。用 AppFrame 的 base 背景 + “settings-like page”容器：内容列约 `960px`、上下留白 `28px`、页内 `clamp(24px,4vw,48px)`、区块间距 24（`ui-plugin-manager/.../PluginManagerPage.module.css:9-46,68-81`）；卡片用 DSH 的 0.5px 中性边/低对比填充与 `radius-lg/xl`（`docs/web-styling.md:29-35`、`ui-theme/.../base.css:24-28`），不要旧彩色 KPI 卡片。图表用原生 Chart，但只画真实查询结果；没有数据时用 DSH Empty/说明，不画示例曲线。
- **现在已具备**：`current_session`/`bootstrap_local`、`list_sessions`、`get_session`、`list_turns_for`（store 方法）、会话事件与 token 用量（内存）。Home 不需要新 store 就能更完整地展示最近会话；`create_session` 可接“新对话”动作。
- **缺口**：
  - **A**：最近会话已可接；`create_session` 已可接“新对话”；但 Home 自己应独立 hydration，不应依赖 Chat 的首屏加载状态。
  - **B**：新增真实 Home 概览 API（或独立用 usage/health 端点）：最近会话分页、按日/模型 token 聚合、当前 Provider/Workspace/服务状态。`turns` 表已有 `model/input_tokens/output_tokens/status`（`model.rs:206-227`、`schema.sql:31-45`），可做真实聚合；目前没有聚合方法或端点。系统 pulse/self-check 需要实际检查 SQLite、gateway、workspace、provider 是否可用；没有 Provider 时明确显示“未配置”而不显示“正常”。
  - **C**：旧 Home 的最近会话、7 日用量、项目、pulse（`HomeView.vue:136,200,242,283-287`）与 `/v1/billing/usage`、`/v1/conversations` 语义可参考；Rust 仅实现了会话列表的一小部分。
  - **D**：不要把旧版静态趋势/营销数字带来；没有价格数据时不要显示金额。
- **最小真实动作集与验收**：真实最近会话（含打开会话、新建会话）；对已落库 `turns` 做 7/30 日 token 聚合（按日/模型）；服务/工作区/Provider 实际状态。验收：预置已知 turns 后 UI 数字与 SQL 聚合一致；切换会话跳到 Chat 并加载对应消息；空库显示空态；查询失败显示真实错误；无 Provider 时不能显示“可用”。
- **依赖/顺序**：会话摘要可立刻做；用量依赖 Billing 用量聚合；健康依赖 config/workspace/provider 状态查询；模型分布依赖 Models。优先级 P1，可在“用量/模型”基础端点落地后与 Billing/Admin 共享数据层。

### 3.2 Chat

- **当前实现**：`chat_page` 在注入 client 时走 `chat_page_with_client`（`shell.rs:1178-1280`），否则显示静态预览（1186-1266，输入/附件/发送只是样式，不假装可点）。已真实接线的动作：用户/会话 hydration、创建会话、加载消息、发送 user 消息、启动回合、会话级 SSE text/thinking、工具卡、approve/reject/edit、cancel、失败重试、持久化历史工具卡、内存 token 用量。状态在 `ChatState`（`chat.rs:1000-1024`）；`hydrate/load_messages/send_message/run_turn_streaming` 等在 `chat.rs:1875-1950` 与 `shell.rs:410-678` 有真实调用；文本/工具按 seq/id 合并并防过期响应。
- **DSH 目标视觉**：DSH Chat 列 max-width 由 `--dsh-chat-content-width` 约束（`ui-chat/.../ChatView.module.css:80-83`）；用户气泡最大约列宽 70.2%（`MessageItem.module.css:17-20`）；助手正文无边框 Markdown、工具/思考为 DisclosureRow、审批卡在 Composer 上方、Composer 比内容列宽 32px（`docs/dsh-visual-redesign.md:36-43`）。当前 Chat 内是普通 `div` 纯文本（`shell.rs:1682` 起注释明确“按原文纯文本渲染”），不满足。
- **现在已具备**：上述 A 类动作；`delete_session` 与 `get_session` 在 trait 中虽存在但 UI 未使用；`SessionStore::rename` 与 `Workspace` 工具、Provider 主链、SSE、审批票据、单 active 回合约束（`agent.rs:9-69,719-723`）。
- **缺口**：
  - **A**：接 `delete_session`；接会话重命名（store 有 `rename_session`，gateway 缺路由）；接 `list_sessions` 分页/“更多”；接入 `login` 表单与 `logout`（client 已有，UI 无）；将 token 用量改为从回合/服务端读取而非仅内存。
  - **B**：会话重命名/归档/置顶/搜索（需 gateway 路由 + 可能的 schema 字段/迁移、client）；Markdown/代码高亮/复制（需 DSH 组件或新 `chat_view` 渲染）；附件上传（依赖 Media 上传与安全 URL）；模型选择（依赖 Models 与会话 model 持久化）；上下文 Inspector/预算/压缩；待审批刷新恢复（现在审批票据只在进程内，PRD 259-278 已列为未完成）；长回合的 client 30s 默认超时（PRD 263-264）。
  - **C**：旧 Chat 的 share/rewind/steer/interrupt/附件/模型切换、session map 等（旧 `ChatView.vue`、`routes_conversation.go:20-31`、`routes_agent.go:56-108`）Rust 未实现；不要把它们伪装成已支持。
  - **D**：旧的 `/v1/conversations` 与 `/v1/agent/submit` 是旧 transport，不要在新 UI 再接一遍；统一用 sessions/turns。旧的“thinking 落库”曾明确未做（PRD 259-263），不要让 UI 暗示可回放 thinking。
- **最小真实动作集与验收**：补登录/登出与会话重命名/删除（真实 2xx/4xx，确认删除后列表消失、其他用户 404）；会话列表分页/更多；消息/回合/审批动作维持现有真实链路并补一条真实网关 E2E；Markdown 在真实转录上渲染且复制可用。验收必须包括：密码登录（非只有 bootstrap）、401 错误、重命名后刷新仍存在、删除后 GET 404、取消/审批/重试仍回归通过、长文本换行、空/错误/加载态、无 Provider 时 503 显示为真实失败。
- **依赖/风险**：登录 UI 与 RBAC/会话 scope 是所有页面入口的前置；模型选择依赖 Models；附件依赖 Media；Markdown 依赖基础组件波次（`chat_view.rs` 拆分在视觉重构阶段 4）；当前 `ChatState` 大而集中（`chat.rs` ~6.6k 行），修改状态时必须保留现有 UI 测试与 SSE/审批回归。

### 3.3 Workbench

- **当前实现**：`workbench_page`（`shell.rs:2763-2820`）只画左侧 4 条灰色骨架条和右侧 `WorkbenchEmpty` + `PagePreview`；无任何交互/数据/客户端调用。页面未 consume client。
- **DSH 目标视觉**：DSH 是文件/编辑器/终端工作台。用 `ui-layout/AppFrame` 三栏/可调轨道（`AppFrame.tsx`、`columns.ts:13-31`）作为壳；内容采用 `ui-dockkit` 的 Dock/Pane/Tab 结构（`ui-dockkit/src/client/components/{DockSurface,PaneTree,TabLayout}.tsx`），文件树用 `ui-sidebar-files`（`FileTree.tsx`、`FilesBody.tsx`），代码查看/编辑用 `ui-code-viewer`（`code-viewer.tsx`、`editor.ts`）。右栏/底部抽屉可放 Git/终端；空态使用 DSH Empty，不要旧 Ant 三栏骨架。
- **现在已具备**：引擎 `Workspace`（路径守卫、`list_files`/`read_file`/`write_file`、大小限制）与审批工具注册表（`workspace.rs:29-136,388-410`）；这是仅有的可复用工作区后端。无 HTTP/client 暴露，无项目/受信任根注册，无搜索/Git/检查点/终端。
- **缺口**：
  - **A**：`Workspace` 的读取/列目录/写入是已有内核能力，可由新 gateway 路由复用；但必须作为新的“用户工作区 API”设计，不能直接让 UI 调 engine（PRD 依赖方向 `ui -> client -> gateway/engine`，`prd-gpui-kit-rewrite.md:808-810`）。用户手工写入与 Agent 工具写入是两条权限语义，是否都需审批/审计**待确认**。
  - **B**：受信任工作区/项目模型（root、归属、是否选中、路径白名单）；gateway 文件 API（列目录、读、写、内容搜索、可能 rename/delete/create）；搜索（ignore/grep 或受限遍历）；Git（status/diff/stage/commit/branch/log/push/pull/PR 等，按范围裁剪）；检查点/影子工作区；终端 PTY；client 方法（含流式）；UI 编辑器/Diff/终端。
  - **C**：旧 Workbench/项目能力在旧 `routes_conversation.go:73-130`、`frontend-vue/src/api/projectFiles.ts`、`projectChanges.ts`、`projectVcs.ts`、`checkpoints.ts` 与 `python-engine/app/shadow/**` 有完整语义（文件、Git、检查点、影子 apply/sync/discard）；Rust 只有 3 个文件工具。
  - **D**：旧 `device-fs`/远程设备桥、浏览器自动化、IM 控制等不是本页最小范围，不要顺手搬进 Workbench；桌面本地 OS 专属能力在 Web 上不能显示为可用（Web 的工作区语义需产品拍板，见 §8）；旧 1px 边框/旧三栏样式不要保留。
- **最小真实动作集与验收**：选/绑定一个受信任根 → 真实文件树 → 打开真实文件（只读）→ 编辑保存（走路径/大小/归属守卫，用户确认）→ 内容搜索 → Git 只读状态/diff。验收：写入磁盘后重新打开内容一致，越界/symlink/junction/超限全部拒绝且不落盘，跨用户/跨项目 404，断网/错误显示真实失败；Web 端若只有远程项目，必须用服务端项目根并有同等 RBAC，不能渲染本地路径选择按钮。
- **依赖/风险**：工作量最大、交互与性能要求最高（PRD M3，`prd-gpui-kit-rewrite.md:925`）；文件编辑会新增审计/权限/敏感内容风险；`gpui-kit` Dock/Editor/终端能力与 Windows IME 需单独验收；不要先做 Git 再补基础文件安全。

### 3.4 Knowledge

- **当前实现**：`main_area` 走 `empty_page`，只显示 `PagePreview`（`shell.rs:2914-2934`）。无列表、文档、索引、检索、设置。
- **DSH 目标视觉**：DSH 无知识库管理页。列表采用 `PluginManagerPage` 的 960 容器 + 行卡/搜索工具栏；文档详情用 `ui-code-viewer`/Markdown 查看器（`ui-code-viewer/code-viewer.tsx`、`ui-skill/SkillRow.tsx` 的深色代码块处理）；分块/索引进度用 DSH Progress/DisclosureRow；不要把旧 Vue 的树+表格原样搬来。DSH 文档查看器/插件页均使用 0.5px 中性分隔和 base 背景。
- **现在已具备**：Rust 无任何 KB 代码；旧 `frontend-vue/src/api/knowledge.ts` 与 `python-engine/app/knowledge/**` 有完整语义，`contracts/frontend-api-paths.json:126-141` 保留 API 形状参考。
- **缺口**：
  - **A**：无。
  - **B**：KB/Document/Chunk/Index 表；上传/解析（txt/md 起步，PDF 等按范围）；分块与索引任务/进度；检索（先词法 FTS，Embedding/向量可后置但 UI 不得假称语义检索）；查询返回来源片段；设置/验证；gateway RBAC 路由；client methods；UI 列表/详情/上传/状态/检索。
  - **C**：旧 API 的 CRUD、文档上传/预览、`/v1/kb/{id}/build`、`query`、`reindex`、status、settings verify（`knowledge.ts:142-424`；旧 `routes_proxy.go:263-269` 的 KB 路由转发/`internal/api/kb_file_types.go`）；Python 侧的索引/检索/进度/设置存储（`python-engine/app/knowledge/{service,runtime,status,settings_store,llm}.py`）。
  - **D**：不要为“看起来能用”内置演示文档或固定答案；旧 SaaS 配额/计费字段如超出当前部署形态应隐藏；PageIndex sidecar 是旧实现，不能把其存在当作 Rust 已具备检索。
- **最小真实动作集与验收**：新建 KB → 上传真实文本/Markdown 文档 → 服务端解析/分块并显示索引状态 → 检索返回真实命中段落及文档定位 → 删除文档后检索不再命中 → 索引失败真实报错。验收：上传越权/路径穿越/超大/不支持类型被拒；检索空命中显示空态；重启后 KB/文档/索引仍在；若只做词法检索，UI 明确标“关键词”而非“语义”。
- **依赖/顺序**：依赖通用上传（与 Media 共用）与后台任务/错误模型；Embedding/Provider 若在范围则依赖 Models/Provider 扩展；搜索索引是 Memory 的共享基础设施，建议由同一后端组一起设计（见 §7）；优先级 P1（M4）。

### 3.5 Memory

- **当前实现**：`empty_page`（`shell.rs:2914-2934`）。无记忆列表、搜索、整理、冲突。
- **DSH 目标视觉**：DSH 无记忆页。采用 Settings 的 section 结构（`ui-settings-general/.../SettingsRoot.module.css:109-132` 的外壳思路在页面内用内容列）或 plugin-manager 列表行；条目 = 名称/摘要/作用域/更新时间，操作放行尾菜单；分区用 DSH DisclosureRow/Setting 行；不要 Ant 表格默认边框与 SVG 图标堆叠。若显示分类统计，必须来自真实聚合。
- **现在已具备**：Rust 无；旧 `frontend-vue/src/api/memory.ts` 与 `python-engine/app/memory/{manager,profile,summaries,conflict_manager,vector_backend}.py` 有 L2 记忆、L3 摘要、作用域、检索、整理、冲突语义；`contracts/frontend-api-paths.json:151-161` 列出旧路径。
- **缺口**：
  - **A**：无。
  - **B**：Memory profile 表（id/scope/内容/标签/来源/时间/软删）、scope 模型（global/项目，依赖 Workbench 项目）、CRUD、搜索（FTS 起步）、摘要（L3）、整理任务、冲突表与裁决、导出/清除/保留策略；从回合抽取记忆/摘要的后台流程（依赖 LLM Provider，不能在页面里伪造“整理成功”）；gateway/client/UI。
  - **C**：旧 `memory.ts:87-399` 已有 list/upsert/update/delete/purge/move-scope/search/summaries/organize/conflicts 全部契约，Python `memory` 模块已有语义；Rust 全空。
  - **D**：旧 L2/L3 的向量后端细节不能假装已实现；没有项目模型时“项目作用域”不能是可点但无效的下拉；旧 SaaS 的“购买/配额”不属于记忆页。
- **最小真实动作集与验收**：手动新建/编辑/删除一条 L2 记忆（真实落库、作用域校验）→ 关键词检索命中/空态 → 删除后消失 → 重启保留。整理/冲突裁决只有在该后台流程真实存在时才开放；否则按钮移除或明确说明未启用，不能返回“成功”。验收：跨用户/跨项目不可见，purge/clear 有确认且真实影响行数，软删/保留语义与旧契约一致。
- **依赖/顺序**：依赖项目 scope 与（若做摘要/整理）Provider + 后台任务；搜索基础设施与 Knowledge 共用。优先级 P1；先做 CRUD + 词法检索，再做抽取/整理，避免先上“AI 整理”的假成功。

### 3.6 Skills

- **当前实现**：`empty_page`（`shell.rs:2914-2934`）。无技能列表/启用/运行/安装。
- **DSH 目标视觉**：DSH 没有技能管理页，但技能在 Chat 中以 `SkillRow` 展示（`ui-skill/SkillRow.tsx:95-146`、`SkillRow.module.css:3-74`：DisclosureRow + 紧凑指令卡，代码块 0.5px 边、`radius-lg`、指令 11px 标签）。管理页借用 `PluginManagerPage` 的 960 列、mobile 适配与搜索/过滤 toolbar；技能详情用同一 `instructionsCard` 语言，不要铺满屏幕的 Markdown 大卡片。
- **现在已具备**：Rust 无技能存储/加载/执行；只有 `ToolRegistry`。旧 API（`index.ts:1689-1748`、`SkillsView.vue:260-447`）与 `python-engine/app/skill/**`、`app/tools/skill.py` 有来源/启停/`auto_inject`/升级/运行/安装/发现/生成语义；`contracts/frontend-api-paths.json:177-178`。
- **缺口**：
  - **A**：无（`ToolRegistry` 可最终承载技能工具，但没有技能适配器/加载器）。
  - **B**：Skill 元数据/内容/来源/enabled/auto_inject/store；本地目录加载与校验；tool 注入到按回合的工具集（当前 `AgentService` 工具全局，`agent.rs:719-723`，必须改为按会话/Agent/技能组合）；install/discover/upgrade 需 URL 白名单、大小限制、用户确认；Run 需参数表单/校验；gateway/client/UI。
  - **C**：旧 `SkillsView.vue:260-524` 的 enable/meta/upgrade/delete/run/install/discover/generate 与 `/v1/skills` 路由；Python `skill/{manager,store,skillmd,upgrade,generate}.py`；旧契约可复用流程，不可直接搬运执行逻辑。
  - **D**：安装任意远程技能/执行任意命令不能作为“后续安全再补”的临时实现；在这次 UI 重构中，若信任/安装链未实现，安装按钮必须不可用且页面诚实说明，不得显示假“已安装”。旧 `auto_inject` 的复杂策略若暂不做，不要保留可切换的假开关。
- **最小真实动作集与验收**：从受信任目录加载本地技能（SKILL.md 真实解析）→ 列表/详情 → 启用/禁用持久化 → 在 Chat 工具集中按启用状态出现/消失（需动态工具集）。验收：禁用后 Provider 请求不再含该工具；坏格式/缺失文件报错；无远程安装时按钮禁用；技能调用产生真实 tool call/result，不伪造。
- **依赖/顺序**：依赖动态工具集（Skills/Agents/Plugins 共用，必须作为公共设计，而不是各自改一遍）、Provider（Run）、Markdown 组件；优先级 P1。

### 3.7 Agents

- **当前实现**：`empty_page`（`shell.rs:2914-2934`）。无 Agent Profile 列表/编辑/运行/历史。
- **DSH 目标视觉**：DSH 有 `ui-agent-preset` 的 AgentPresetSection（`packages/client/ui-agent-preset/src/client/AgentPresetSection.tsx`）和 settings section 卡片（`ui-settings-models/.../ModelsSection.module.css:6-76` 的 section 720/卡片/0.5px 边/`radius-xl` 可借用）。管理页 = 顶部标题 + 搜索/过滤 + Profile 卡片行 + 右侧/弹层编辑器；不要旧 Vue 表格/大段 textarea 无分组。
- **现在已具备**：`AgentRuntime` + Provider + 工具主链可执行回合（`runtime.rs`、`agent.rs`），但无命名 Agent Profile、无异步 run 记录、无 Agent 列表/会话关联。旧 `index.ts:458-492`、`AgentsView.vue:153-501` 有 name/description/system_prompt/tools/llm_config(`model,max_tokens,temperature`)/max_turns/timeout_seconds/enabled/visibility、run/list sessions、save-to-KB 语义；`contracts/frontend-api-paths.json:73-79`。
- **缺口**：
  - **A**：`AgentRuntime`/回合执行可复用为“运行”内核；`AgentService` 目前是单 Provider + 全局工具（`agent.rs:127-206`），要变成每个 Agent 运行时可注入模型/工具/系统提示。
  - **B**：Agent Profile 表（归属/可见性/字段/版本）、CRUD/启停/默认/复制；run 任务模型与 AgentSession 结果/取消/历史（不能只同步阻塞，UI 需要真实状态）；`llm_config` 与 Models/Provider 联动；工具选择联动 Skills/Plugins；KB 保存联动 Knowledge；RBAC 可见性（private/tenant/public）；gateway/client/UI。
  - **C**：旧 `/v1/agents`（`routes_agent.go` 相关注册）、`/v1/agents/{id}/run`、`/v1/agents/sessions`（`index.ts:458-492`）；旧 AgentProfile 字段（`AgentsView.vue:153-169,356-360`）；旧 run→save to KB。
  - **D**：`/v1/agents/a-1/run` 是契约快照里的样例路径，不要硬编码；旧 SaaS 可见性若当前只有本地 owner，是否保留 tenant/public 需产品确认；没有真实模型/工具配置时不要提供“运行”按钮。
- **最小真实动作集与验收**：真实 CRUD Profile（落库、按用户隔离）→ 选择已有模型/工具子集 → 发真实任务创建运行会话/结果（或明确等待模型配置）→ 列表可查看结果/状态；删除后历史策略与旧契约一致。验收：未配置模型时运行给出真实 503/错误而非假成功；profile 修改影响下一次运行而非当前回合；跨用户不可见；超时/取消真实落终态。
- **依赖/顺序**：Models（每 Agent 模型）、动态工具集（Skills/Plugins）、后台任务/异步运行（run 记录）、Knowledge（保存结果）。优先级 P1，但建议在 Models + 动态工具集之后。

### 3.8 Plugins

- **当前实现**：`empty_page`（`shell.rs:2914-2934`）。无 MCP server 配置、连接状态、工具列表。
- **DSH 目标视觉**：DSH `PluginManagerPage` 是直接参考：960 内容列、28px 顶留白、sticky 52px header、0.5px 底边、48px 图标卡（`PluginManagerPage.module.css:9-46,68-81,103-160`）；开关/状态/详情用 DSH Setting/Switch/Pill/DisclosureRow；连接状态有真实 dot/文案，不用旧卡片的红绿假灯。
- **现在已具备**：Rust 无 MCP client/registry/插件存储；`ToolRegistry` 只能注册本地进程内工具。旧 `frontend-vue/src/views/PluginsView.vue:225-515` 已列出 CRUD、启停、测试、OAuth status/begin/revoke、per-plugin approval、command allowlist、builtin 列表；`python-engine/app/mcp/{client,registry,oauth}.py`、`plugins/**` 有 MCP/进程宿主语义；`contracts/frontend-api-paths.json:170-172`。
- **缺口**：
  - **A**：无（工具注册表是最终落点，但无 MCP 适配）。
  - **B**：MCP 配置/凭据/状态存储；stdio/http_sse 传输、进程生命周期/崩溃回收、握手/工具发现/调用、超时；OAuth/secret 存储（桌面 DPAPI/服务端密钥）；每个 MCP 工具的 `ToolDefinition` 适配及按会话启用；权限/审批/命令 allowlist；连通测试（真实握手）；gateway/client/UI。
  - **C**：旧 `/v1/plugins`、`/v1/plugins/{name}/oauth/*`、`/test`、`/authorize`、`/approve`、builtin（`plugins.ts:17`、`PluginsView.vue:225-515`）；旧 Python MCP/plugin 管理器。
  - **D**：不能在没有进程隔离/权限审批时开放任意 stdio 命令；旧 dynamic zcode 插件/JS 扩展对 Rust 单进程模型不适合，本次不应作为 UI 可用项；旧 OAuth 若密钥存储未定，不要显示“已连接”。
- **最小真实动作集与验收**：至少一个真实 MCP stdio 或远程配置 → 启动/握手 → 发现工具列表（真实 schema）→ 启用后 Chat 的回合请求出现该工具、调用后得到真实结果 → 禁用/断开后不再出现。若这一步不在本波，页面应保留“空真实列表 + 明确尚未支持”，但**不能宣称 Plugins 完成**。验收：非法命令/未 allowlist 拒绝；进程退出后状态真实变红并可重连；密钥不返回/不落日志；跨用户配置隔离。
- **依赖/风险**：安全优先级最高（任意进程执行/网络/OAuth）；共享“动态工具集”公共设计；OAuth/凭据依赖平台 secret 或服务端密钥方案；优先级 P2，不建议与 UI 波次并行仓促接线。

### 3.9 Market

- **当前实现**：`empty_page`（`shell.rs:2914-2934`）。无源/目录/详情/安装。
- **DSH 目标视觉**：DSH `ui-plugin-market/DiscoverSection` 高度对口：顶部源选择 + 搜索 + 过滤 toolbar，列表行（48px 图标框、0.5px 边、`radius-lg`、行 hover 整行高亮、尾按钮），`DiscoverSection.module.css:1-46,97-180`；详情/安装用 Modal/Sheet；卡片不要旧 Ant 网格大横幅。
- **现在已具备**：Rust 无市场/安装器；旧 `frontend-vue/src/api/market.ts:171-318` 有 catalog/详情/来源 CRUD/install/uninstall/enabled/disabled/installed；`python-engine` 侧有市场抓取/信任/安装逻辑；`contracts/frontend-api-paths.json:142-148`。
- **缺口**：
  - **A**：无。
  - **B**：Market source 表、远程 index 抓取（SSRF/DNS/redirect/大小/超时守卫）、条目/版本模型、安装/升级/卸载/启停的事务与文件布局、信任/签名/校验、来源与安装的权限；安装后的 Agent/Skill/Plugin 注册联动；gateway/client/UI。
  - **C**：旧 `/v1/market/catalog|items/{id}|sources|install`（`market.ts:171-318`）以及旧 Go `market_install.go`、`market_sources.go`、`market_trust_api_test.go` 的信任/安装语义。
  - **D**：旧市场同时承载 Agent/Skill/Plugin 多种 kind；新栈若先做市场，必须统一资源注册/安装器，不能为每种 kind 复制四套；未知/未签名插件不得默认可执行；旧示例条目/假安装结果不能进 UI。
- **最小真实动作集与验收**：至少一个真实可配置源 → 拉取真实目录 → 详情/版本 → 安装一个受信任资源（先选纯数据型 Agent/Skill，避免先执行插件）→ 安装列表与启停真实读写 → 卸载清理。验收：不可达源显示真实错误；重定向到内网/非白名单协议被拒；校验和/签名失败不落地；安装后可被对应页面读取；卸载后历史和文件按策略处理。
- **依赖/风险**：与 Plugins/Skills/Agents 的安装与信任链强耦合；网络抓取与执行安全风险高；不要先做“安装”再做校验。优先级 P2；建议在 Plugins/MCP 与 Skills/Agents 基础模型稳定后做。

### 3.10 Media

- **当前实现**：`empty_page`（`shell.rs:2914-2934`）。无上传、网格、文件夹、预览、签名 URL。
- **DSH 目标视觉**：DSH 无媒体库页。用 `PluginManagerPage` 的页面容器 + 图标/卡片视觉扩展成媒体网格：每个 tile 使用 `radius-lg/xl`、0.5px 边（仅图片/需要边界处），hover 行/卡用 DSH `interactive-bg-hover`，详情用 Sheet/Popover，预览失败有占位；不要旧 Ant Upload 列表的原样样式。DSH `DiscoverSection` 的 48px artwork 框是缩略图容器的参考（`DiscoverSection.module.css:122-133`）。
- **现在已具备**：Rust 无；client 无 multipart/Blob；旧 `MediaView.vue:362-1081` 有列表/文件夹/上传/重命名/移动/批量删除/复制/share/folders/tags，旧 `index.ts:991-1054,1579` 有 `/v1/media/upload`、分块 `/v1/uploads`、`/v1/media/{id}/sign`、URL 来源校验；Python `media/{store,attachments,analyzer,pdf_text,s3_store}.py`。
- **缺口**：
  - **A**：无上传后端可接；网关请求体上限/现有限制需确认（`gateway/config` 中 max body）。
  - **B**：媒体资产表（归属/文件夹/类型/大小/hash/storage path）、文件存储（本地 FS/对象存储）、multipart/chunk 上传、MIME/extension/内容嗅探、大小与配额、缩略图/图片预览、PDF/Office 预览（WebView/popup 或降级）、签名访问 URL、删除/复制/移动/重命名/文件夹；native/wasm multipart 与二进制下载；gateway/client/UI。
  - **C**：旧 `MediaView.vue` 与 `api/index.ts` 的上传/签名/文件夹/复制语义；旧 `python-engine/app/media`；`routes_media.go` 及上传相关 Go 路由。
  - **D**：不要保存 base64/把任意 URL 当 `img src`；旧 URL 白名单/来源校验（H65）必须在 Rust 重新实现；未实现前不要显示“上传成功”toast；S3/对象存储若桌面单机不需要，隐藏而非假配置。
- **最小真实动作集与验收**：客户端上传一个真实小文件 → 服务端校验并返回资产 id → 列表可见 → 图片缩略图/文本预览可用 → 鉴权签名 URL 可访问、过期/越权不可访问 → 删除后 404。验收：跨用户 404；伪造 MIME/超大/路径穿越拒绝；磁盘真实落文件；Web 浏览器上传（Blob/FormData）与桌面同样通过；失败保留重试且不报成功。
- **依赖/顺序**：上传基础同时被 Chat 附件、Knowledge 文档、Profile 头像复用；需要 `chiron-client` 双端二进制传输与平台/存储决定（本地 FS vs S3）。优先级 P2（但上传基础越早越好）。

### 3.11 Notifications

- **当前实现**：`empty_page`（`shell.rs:2914-2934`）。无列表/未读数/已读/删除。
- **DSH 目标视觉**：DSH `AccountNotifications`（`packages/client/ui-account-notifications/src/client/AccountNotifications.tsx`、`.module.css:3-16`）：紧凑通知卡、标题 14/20 500、正文 14/22、操作按钮 outline、右上关闭、250ms 过渡、最多 280px 浮层。页面版在内容列内堆叠这些卡 + 过滤（全部/未读）+ 批量已读；不要旧 Ant Card 大白块。
- **现在已具备**：Rust 无通知表/路由/客户端；旧 `frontend-vue/src/api/notifications.ts` 只有读/标已读/删除，明确**没有创建 HTTP 接口**，因为通知只能由系统事件产生（`notifications.ts:4-15,71-124`）。旧实现的两个真实来源是子 Agent 失败与分享被管理员撤销（`notifications.ts:18-19`）。
- **缺口**：
  - **A**：无。
  - **B**：通知表（user/tenant/kind/payload/session_id/read/read_at/created_at）、列表/未读计数/批量已读/单条删除/清理、网关/client/UI；**真实生产者**是前置条件：Rust 目前没有 subagent 失败（无 subagent 实现）、没有 share 撤销（无 share 实现）。需要产品确认新生产者（例如恢复 running 回合失败、审批等待超时等；不能凭空造支付通知）。生产者必须幂等、按租户/用户隔离。
  - **C**：旧 `notifications.ts` 的 list/unread/mark/delete/clear；旧 Go `notifications.go`；旧两种系统来源（`subagent_events_relay.go`/`admin_shares.go` 的文字注释）。Rust 无对应生产链。
  - **D**：旧 SaaS 的“支付成功/套餐到期/配额变更/加入团队”文案是残留，**不要恢复**（`NotificationsView.vue` 顶部注释已明确指出旧页面曾只是占位，真实来源仅两类；旧 locale 的支付类通知无生产者）；不能提供“新建通知”客户端 API，否则会变成假通知入口。
- **最小真实动作集与验收**：先实现真实系统生产者（至少一个有真实触发的 Rust 事件）→ 落库 → 列表/未读/已读/删除真实工作 → 刷新保留 → 按当前用户隔离。验收：生产者触发一次只出现一次（幂等）；点击跳转 session 真实存在；删除/标记返回真实计数；无生产者时空态诚实显示；不得靠 seed/演示数据演示。
- **依赖/顺序**：若采用“回合恢复/审批事件”等新语义，需产品确认并补相应事件钩子；若等待子 Agent/Share，则延后。列表后端工作量小，可先做但不代表页面完成。优先级 P1（基础能力），但“生产者”是未决项。

### 3.12 Billing

- **当前实现**：`empty_page`（`shell.rs:2914-2934`）。无用量、预算、价格、导出。
- **DSH 目标视觉**：DSH 无计费页；用量读数采用 `ui-chat/StatsPills` 与 `TurnUsagePanel` 的克制数字/标签/分隔样式（`StatsPills.module.css:6-60`、`TurnUsagePanel.module.css:4-49`），页面用 Settings/PluginManager 的 section 容器；图表用原生 Chart，金额/价格用等宽数字与可复制表格；不要旧 Ant 大号渐变色卡片。
- **现在已具备**：`turns` 表保存 `model/input_tokens/output_tokens`（`model.rs:206-227`、`schema.sql:31-45`），回合最终响应有 `TurnResult.input_tokens/output_tokens`（`client.rs:103-118`）；但无聚合端点/client/价格/预算。`usage.ts:1-19` 的预算是“当前用户日费用（分）”，不是 token-only；旧 `BillingView.vue:533,571,610` 使用真实 usage/price-coverage/export。
- **缺口**：
  - **A**：已有 token 源数据，可新增真实聚合（不是现成 API）；没有其他 A 类接口。
  - **B**：usage 聚合（按日/模型/状态；需 DB 查询与新 DTO）、价格表与来源/币种/生效时间、成本计算、预算/配额、导出 CSV、路由建议（旧有，需真实价格/调用数据）；若本地使用用户自带 key，区分“本地 token 用量”与“团队计费”；gateway/client/UI。价格/金额不能用前端硬编码假数据。
  - **C**：旧 `/v1/billing/usage`（`BillingView.vue:533`）、`/v1/usage/budget`（`usage.ts:11`）、`/v1/billing/routing-suggestions`（`usage.ts:47`）、`/v1/admin/model-prices`/price-coverage/sources（`BillingView.vue:302,571`、`routes_admin.go:83-96`）；旧 Go `billing_usage.go`、`billing_pricing` 模块、Python `pricing/sync.py`。
  - **D**：本地无价格/无计费模式时，不要显示金额、预算百分比或“节省金额”；旧 SaaS 套餐/支付入口不属于此页；`auto_switch` 路由建议绝不自动切模型（旧 `usage.ts:22-72` 明确只读建议）。
- **最小真实动作集与验收**：真实 token 聚合（日期范围/模型/回合数）→ 有价格数据时才计算成本并在 UI 标币种/价格来源 → CSV 导出与列表一致。验收：与 SQL 数据一致（含失败/取消回合口径）、时间区间/时区明确、无价格时明确显示“未配置价格”；权限正确；不允许前端估算冒充账单。
- **依赖/顺序**：依赖模型目录（model↔provider 映射）和价格管理（Admin/Billing 共用）；先 token 后成本，先聚合后预算/建议。优先级 P2。

### 3.13 Models

- **当前实现**：`empty_page`（`shell.rs:2914-2934`）。没有模型列表、Provider 配置、密钥、连通性测试。实际模型由桌面环境 `CHIRON_OPENAI_API_KEY/MODEL/BASE_URL` 在启动时注入单一 Provider（`desktop/src/agent.rs:4-8`、`runtime.rs:384-395`；PRD 1.1 162-164）。
- **DSH 目标视觉**：DSH `ui-settings-models/ModelsSection` 是直接参考：section max 720、卡片 0.5px stroke、`radius-xl`、12/14 padding、row 图标/名称/标签/操作（`ModelsSection.module.css:6-76`）；模型页截图 `docs/user/guide/providers-models-page.png`、`providers-custom-form.png`（DSH 仓库内）；用 DSH Select/Form/Modal/Tag，不要旧 Ant Select/Modal 皮肤。
- **现在已具备**：单一 OpenAI-compatible Provider + env 配置；`SessionSummary.model` 当前不持久化（`client.rs:181-182` 明确说明 gateway 不持久化 model）；无公共 `/v1/models`；无模型表/provider 表/密钥 API。
- **缺口**：
  - **A**：可把当前 env 配置暴露为“已配置的单个 provider/model”只读状态（需要新只读接口，不是已有端点）；engine 的 Provider 构造可参考，但需工厂化。
  - **B**：Model/Provider 表、Provider 类型/协议、Base URL、模型能力、密钥引用（不返回明文）、启用/默认/权重（若需要）、连通性测试（真实请求的最小调用/模型列表）、模型目录 API、会话模型持久化与 per-turn 选择、Provider 工厂/多配置实例；加密/DPAPI/服务端密钥存储；gateway RBAC（admin 写，用户可读可用模型）；client/UI。
  - **C**：旧 `/v1/models`（`index.ts:1651`）、`/v1/admin/models` CRUD/batch（`modelAdmin.ts:30-70`）、`/v1/admin/llm-providers`（`modelAdmin.ts:89`）、`/v1/admin/api-keys` 密钥池（`admin.ts:600-623`）；旧 ModelsView/ProvidersView 语义；旧 engine providers 支持 Anthropic/Responses 等（`python-engine/app/providers/**`），Rust `openai.rs:18-20` 不支持。`contracts/frontend-api-paths.json:162,30-38`。
  - **D**：不要列出引擎不支持的协议/Provider 伪装可选；旧 OpenAI Responses/Anthropic 需要新 provider 实现才能上 UI；没有用户密钥存储时不要允许输入密钥后只保存在前端内存并报“已保存”。
- **最小真实动作集与验收**：至少一个真实 OpenAI-compatible Provider 配置（密钥安全存储）→ 模型列表/测试连通性 → 在 Chat 选择并让回合实际使用该模型 → 重启保留配置且密钥不回显 → 删除/禁用生效。验收：无 key/错 key/超时显示真实错误；API key 不出现在 client 返回值/日志；跨用户不可见（团队）；`SessionSummary.model` 真实更新；模型未配置时 Chat 模型选择禁用而非假选项。
- **依赖/顺序**：密钥/平台安全方案、engine Provider 工厂、会话/回合模型字段、Billing 价格映射、Admin Providers。优先级 P1，是 Chat 模型选择、Agents、Billing 的前置。

### 3.14 Profile

- **当前实现**：`empty_page`（`shell.rs:2914-2934`）。没有当前身份展示、编辑、登出、密码/2FA/API keys。旧 `ProfileView.vue:1-29` 只是 `SettingsPanel` 外壳 + 修改密码入口。
- **DSH 目标视觉**：DSH `ui-settings-account` 的 `AccountSection.tsx`/`AccountMenu.tsx`/`SignOutDialog.tsx`/`AccountAvatar.tsx` 与 SettingsRoot 的 section 排列；头像/账号行/退出确认用 DSH Setting/AlertDialog；内容宽度约 720，卡片 0.5px 边/`radius-xl`。
- **现在已具备**：client 可 `current_session` 得到 `AuthUser`（id/email/name/role/nickname/username/tenant_id/password_set，`chiron-contract` 的 `AuthUser` 定义）；`logout` 方法存在但 UI 无调用；store 有 `get_user/update_user`（`store.rs:1180,1245`）但 gateway 不暴露；无改密/2FA/API key。
- **缺口**：
  - **A**：可立即显示真实身份、角色并用 `logout` 真正退出；`update_user` 可复用但缺 gateway 路由（A+B）。
  - **B**：`GET/PATCH /v1/auth/profile`（名称/昵称/邮箱/用户名，按当前用户）、改密（旧密码校验 + Argon2id 重哈希 + 吊销其他 token）、2FA/恢复码（若纳入本阶段）、用户 API key（创建一次性明文/列表/吊销，不能有 `key_hash` 泄漏）、会话/设备列表（若做）；gateway/client/UI；密钥/令牌安全。
  - **C**：旧 `SettingsPanel.vue:28,57-72`（tts 通过 `/v1/auth/profile`）、旧 `/v1/auth/profile`、`/v1/auth/password/*`、`/v1/api-keys`（`userApiKeys.ts:34-53`）、旧 desktop 2FA IPC（`contracts/desktop-ipc.json` 的 begin/confirm/status/regenerate 类通道）；旧 2FA/Windows Hello 在 PRD §3.2 也明确是桌面范围，但当前 `chiron-platform` 只有 paths/url_policy/secret/single_instance（`platform/src/lib.rs:1-16`），无 2FA/Hello。
  - **D**：旧 Profile 没有 API key 页面的导航项时不要硬塞假“API keys”开关；旧 SaaS 订阅/账单入口不属于 Profile；2FA/Hello 未实现时不能显示“已启用”。
- **最小真实动作集与验收**：显示当前真实身份 → 编辑显示名/昵称并持久化 → 登出清 token 且回登录流程 → 旧密码改密（若纳入）。验收：未登录 401；修改后 `GET /v1/auth/session` 返回新值；改密后旧 token/旧密码失效（按设计）；不返回密码哈希/令牌；跨用户不可改。API keys 若要保留，必须完成真实创建一次性展示/吊销。
- **依赖/顺序**：依赖登录流程与 gateway auth 扩展；2FA 依赖平台安全（Windows Hello/secret）与产品范围确认；优先级 P1。

### 3.15 Settings

- **当前实现**：`settings_page`（`shell.rs:2860-2912`）只有主题选择（`ThemeName::ALL`）与语言选择（`Lang::ALL`）；操作只更新 `AppShell` 字段，不写任何持久化。无设置分区、快捷键、外观、连接、组件、2FA、工作区等。
- **DSH 目标视觉**：DSH SettingsRoot 是设置面板参考：824×800、左 212 导航、`radius-panel 20`、层 2 背景与外阴影（`SettingsRoot.module.css:98-132`）；section 内容 max 720、卡片 0.5px 边/`radius-xl`/12-14 内边距（`ui-settings-models/ModelsSection.module.css:6-76`）；窄屏 767px 转全屏/横向导航（`SettingsRoot.module.css:267-340`）。Chiron 是独立页面时沿用同一 section 样式，不要保留旧标题栏/1px 边框。
- **现在已具备**：`ChironTheme` 旧 23 字段与 DSH token 已完成（第一波）；`ThemeName`/`Lang` 切换状态；`ThemeName::ALL`/`Lang::ALL`；store 全局 `settings` key/value（`store.rs:1428-1478`，无 per-user scope）；desktop config 仅 api_base_url/request_timeout（`desktop/src/config.rs:34-48`）；无 client prefs。
- **缺口**：
  - **A**：主题/语言切换调用链已有；把当前值持久化是缺口。store `settings` 可做桌面全局配置载体，但需决定是否按用户/租户；不能直接拿全局表当个人偏好。
  - **B**：偏好模型与持久化（desktop config 或 DB 按用户/租户；Web localStorage/服务端）；加载/保存/默认/损坏回退；设置分区与状态：外观（主题/字号/语言/RTL）、连接（API 地址/超时，桌面只读显示或受控编辑）、Provider/Workspace 摘要、快捷键、语言、TTS（若保留）、2FA/安全、组件健康/版本/更新、组件与 workspace 隔离（若范围）；settings 写入失败的真实错误；client/平台适配器/UI。
  - **C**：旧 SettingsPanel 的外观的 local store/language、tts `/v1/auth/profile`、快捷键、桌面 OS/2FA/组件/版本/运行模式；`frontend-vue/src/components/settings/SettingsPanel.vue:28,57-72`；旧 admin settings 类别 `/v1/admin/settings`（仅 admin）。旧设置并非全部后端 API 化，不能照搬得每个卡片都有“保存”。
  - **D**：当前页面所有不存在的设置项不应以不可点装饰卡片伪装；旧的 zcode-skin/强调色调校与 DSH 冲突时按 `docs/dsh-visual-redesign.md:7-9` 以 DSH 为准，不要恢复旧主题数值；桌面专有设置（2FA、更新、本地组件）在 Web 不应显示为可用。
- **最小真实动作集与验收**：主题/语言当前值在桌面重启与 Web 刷新后保留；设置加载失败显示真实错误/回退默认；主题切换即时生效且持久化；RTL 阿拉伯语切换真实布局；API 地址/超时至少真实显示当前生效配置（桌面）；所有“保存”操作有真实持久化和失败反馈。验收：重启/刷新后读回同值；无变化不报成功；**不**把仅内存变化当保存。主题持久化应先于视觉重构验收，因为 DSH 截图基线需要可复现主题。
- **依赖/顺序**：偏好持久化是跨端公共设计（desktop config vs DB vs browser storage），先做抽象与实现再扩设置分区；全局 `settings` 表是否扩 scope 需定；优先级 P0。

### 3.16 Admin

- **当前实现**：`empty_page`（`shell.rs:2914-2934`）。`NAV_ITEMS` 对所有用户显示 Admin（`shell.rs:51`）；gateway 只有 `rbac` 权限定义，无 admin 路由；用户角色可从 `AuthUser.role` 取得但 UI 未用来门禁。
- **DSH 目标视觉**：DSH 没有统一 Admin 后台，但 AppFrame + SettingsRoot 的分区导航（左侧 section 列表 + 右侧内容，最多 824/960 宽）与 PluginManagerPage 列表语言可直接套用；Admin 是内部多 section 页面：左侧 section 导航、右侧 DataTable/Form/Chart；0.5px 边、`radius-xl` 卡片、DSH AlertDialog 危险确认；不要旧 Ant 管理后台的深色 sider/多级面包屑。图表使用原生 Chart。
- **现在已具备**：`rbac.rs:14-76` 的角色权限常量、owner/admin/member/readonly 映射；`AuthUser.role`；store users list/update/delete、settings、auth token 管理 API（`store.rs:1107-1478`）；sessions/messages/turns 查询和 scoped API。无 admin gateway 路由/审计/指标/价格/分享/通知。
- **缺口**（按子页归并）：
  - **A**：用户列表/角色更新/删除、全局 settings 可复用 store 方法，但需 admin 路由与 UI；会话/用量数据可用于监控/审计基础；权限点已有。
  - **B**：owner/admin 服务端 RBAC 中间件与 UI 门禁；审计事件表与写入（覆盖管理写、登录、审批、文件操作）、用户管理（含 disabled/force-logout/邀请/重置密码字段）、模型/Provider/密钥池、价格/用量、通知/分享、Personas、市场/KB 管理、监控指标/历史、诊断/服务/依赖/数据存储（按部署模式）、导出/保留策略/备份维护；gateway/client/UI；管理页每个写操作必须审计。
  - **C**：旧 `/v1/admin/**` 大量路由见 `routes_admin.go:42-245`；旧 admin 子路由（PRD 附录 C `prd-gpui-kit-rewrite.md:1013-1016`）：monitor(overview/performance/queue/cache)、providers、users、audit、personas、settings、shares、datastores(redis/database)、diagnostics、service、knowledge、market、deps；旧 `admin.ts:155-1422` 是完整前端契约。
  - **D**：本地单进程模式没有 Redis/Postgres/队列/多引擎，`redis/database/queue/engines/deps` 等页不能造数据；应按部署模式显示真实状态或“该部署不支持”；旧 SaaS 计费/租户/邀请若不做团队模式则隐藏；不要做“可提权但没有审计”的管理动作。
- **最小真实动作集与验收**：先做服务端角色门禁 + Admin 内部导航；真实用户列表 + 角色修改（写审计）；真实审计列表分页/导出（从真实审计表）；真实全局设置读写（写审计）；Monitor 只显示真实指标（没有指标采集就不显示图表）。验收：member 访问 admin 路由 403、导航不显示/不进入；每次写操作产生审计行；跨租户不可见；无效/失败操作返回真实错误；与部署无关的 section 用明确“不支持”而不是假卡。
- **Admin 子页对照**：

| 旧子页/能力 | 旧路由/契约 | Rust 现在 | 归属缺口与优先级 |
| --- | --- | --- | --- |
| Users | `admin.ts:1221-1261`、`routes_admin.go:42-55` | 仅 store users CRUD | 需 disabled/邀请/重置密码/force-logout/token 撤销、审计；P1-P2 |
| Audit | `admin.ts:1389-1394`、`routes_admin.go:68-69` | 无 | 审计表/写入/分页/CSV；P1（所有管理动作前置） |
| Settings | `admin.ts:685-690`、`routes_admin.go:225-226` | 全局 settings 表 | 分类/校验/审计/按部署；P1 |
| Models/Providers/Keys | `admin.ts:600-639`、`modelAdmin.ts:30-89`、`routes_admin.go:192-220` | 无 | 与 Models 页共用模型/Provider/密钥；P1 |
| Billing/Usage/Price | `admin.ts:1081`、`routes_admin.go:83-96`、`BillingView.vue:533,571` | turns 有 token | usage 聚合/价格/coverage/导入；P2，与 Billing 共用 |
| Monitor(overview/performance/queue/cache) | `admin.ts:228-290`、`routes_admin.go:142-171` | 无指标存储 | 真实指标/历史采集；单机模式 queue/cache/redis 不适用，需模式化；P2 |
| Diagnostics/Service/Deps | `admin.ts:982-1052,1294-1354`、`routes_admin.go:56-69,225-239` | 无 | 诊断/依赖安装/服务管理（高风险、旧 Python/系统依赖）；大部分延后或按部署隐藏；P2/P3 |
| DataStores(redis/database) | `DataStoresView.vue`、`admin.ts:196-221` | 仅 SQLite | 单机仅真实 SQLite 状态；Redis/Postgres 不伪造；P3 或条件隐藏 |
| Shares | `admin.ts:1148-1171`、`routes_admin.go:155-159` | 无 share 功能 | 先做 share 模型/路由，再做管理；P2 |
| Personas | `personas.ts:59-81`、`routes_admin.go:115-119` | 无 persona | persona 表/CRUD/default；P2 |
| Knowledge Config | `admin.ts:1334-1354`、`routes_admin.go:236-239` | 无 KB | 依赖 Knowledge；P2 |
| Market Sources | `MarketSourcesPanel.vue`、`market.ts:210-225` | 无 market | 依赖 Market；P2 |
| Plugin allowlist | `admin.ts:1191-1197`、`routes_admin.go:244-245` | 无 plugins | 依赖 Plugins 命令 allowlist；P2 |
| Retention/Backup/Export/Maintenance | `admin.ts:298-304,751,187-205` | 无 | 需数据生命周期/备份/审计；P2-P3，导出含敏感数据必须审计/限权 |
| Onboarding funnel | `admin.ts:1113` | 无 onboarding | 无数据则不显示；待确认是否要重做 onboarding；P3 |

## 4. 页面清单总表

| 页面（NAV_ITEMS 顺序） | 当前状态（依据） | 主要后端缺口 | 优先级 | 是否可立即接线（用现有 client/store/engine） |
| --- | --- | --- | --- | --- |
| Home | 部分：最近会话 + 跳转 tile；`shell.rs:1056-1176` | usage 聚合/健康/模型分布；独立 hydration | P1 | 部分：最近会话/新建会话可；其余否 |
| Chat | 真实主链 + 纯文本壳；`shell.rs:1178-1280`、`chat.rs:1000-1024` | 登录 UI、重命名/删除/分页、Markdown、附件、模型选择、会话元数据 | P0 | 部分：现有主链是；扩展否 |
| Workbench | 占位骨架；`shell.rs:2763-2820` | 项目/工作区 API、编辑/搜索/Git/终端/检查点；仅引擎 3 工具 | P1 | 否（只能复用 engine 内部 Workspace，无 HTTP） |
| Knowledge | 空占位；`shell.rs:2914-2934` | KB/文档/索引/检索/上传/任务 | P1 | 否 |
| Memory | 空占位 | 记忆/摘要/搜索/整理/冲突/作用域 | P1 | 否 |
| Skills | 空占位 | Skill store/加载/动态工具/安装 | P1 | 否 |
| Agents | 空占位 | Agent Profile/run/工具/模型 | P1 | 否 |
| Plugins | 空占位 | MCP 传输/工具/进程/OAuth/allowlist | P2 | 否 |
| Market | 空占位 | 源/目录/信任/安装生命周期 | P2 | 否 |
| Media | 空占位 | 存储/上传/鉴权 URL/预览/文件夹 | P2 | 否（client 无 multipart） |
| Notifications | 空占位 | 通知表 + 至少一个真实生产者 | P1 | 否 |
| Billing | 空占位 | usage 聚合、价格、预算/导出 | P2 | 否（turns 有源数据，无 API） |
| Models | 空占位 | Provider/Model/密钥/连通性/会话模型 | P1 | 否（仅 env 单 Provider） |
| Profile | 空占位 | profile 更新/改密/2FA/API key | P1 | 部分：身份读取/logout 可接 |
| Settings | 部分：主题/语言（仅内存）；`shell.rs:2860-2912` | 偏好持久化、设置分区/后端 | P0 | 否（持久化缺失） |
| Admin | 空占位 | RBAC 路由、审计、各子域 API | P2 | 否 |

## 5. 后端去重缺口汇总

### 5.1 需要新增的领域 API/模型（去重后）

| 域 | 新 Rust 模型/API（建议最小集合，非现有接口） | 可复用旧契约/旧栈语义 | 依赖/优先级 |
| --- | --- | --- | --- |
| 身份/账户 | User profile 更新、改密、禁用/强制下线、token 吊销；admin users 路由 | `/v1/auth/profile`、`/v1/admin/users*`、`routes_admin.go:42-55`、`admin.ts:1221-1261`；store `update_user` 已有 | P0-P1；审计前置 |
| 偏好 | 按用户/租户/本地的偏好存储；外观/语言/快捷键；读取/保存接口或平台适配器 | 旧 SettingsPanel/localStore、`/v1/admin/settings`；store `settings` 仅全局 | P0；不能直接混用全局表 |
| 会话补全 | 会话重命名/归档/置顶（按需）、分页/搜索、会话 model 持久化；client 路由 | store `rename_session/archive_session`、`SessionStore::rename`；旧 `/v1/conversations` 的 update 语义（`routes_conversation.go:20-31`） | P0-P1；与 Chat/Home 共用 |
| 模型/Provider | Model/Provider 表、密钥引用、模型目录、连通性测试、Provider 工厂、会话/回合模型 | `/v1/models`、`/v1/admin/models*`、`/v1/admin/llm-providers`、`modelAdmin.ts`、`admin.ts:600-639`；旧 Python providers | P1；Chat/Agents/Billing/Admin 共用 |
| 用量/计费 | Turn usage 聚合、价格/币种/来源、成本、预算、CSV 导出、路由建议（后置） | `/v1/billing/usage`（视图直调）、`usage.ts`、`BillingView.vue`、`admin.ts:1081`；旧 billing Go/Python | P2；Home/Billing/Admin 共用 |
| 工作区/项目 | Project/受信任根、文件树/读/写/搜索 API、Git、检查点、终端、内容搜索；user write 语义 | `/v1/session-map/projects/*`（`routes_conversation.go:73-130`）、`projectFiles/Changes/Vcs/checkpoints.ts`、旧 `shadow/**`；engine Workspace 已有读/写基础 | P1；Workbench/Agents 文件工具共用 |
| 知识库 | KB/Document/Chunk/Index、上传解析、索引任务、检索、设置/验证 | `/v1/kb*`（`knowledge.ts`）、旧 `knowledge/**`、`contracts/frontend-api-paths.json:126-141` | P1-P2；与 Memory 共用索引/嵌入 |
| 记忆 | L2 profile、L3 summary、scope、CRUD、FTS/向量检索、organize、冲突、保留/清除 | `/v1/memory*`（`memory.ts`）、旧 `memory/**` | P1-P2；与 Knowledge 共用检索 |
| 技能 | Skill 元数据/内容/来源/启停、加载器、动态工具注入、安装/发现/升级 | `/v1/skills*`（`index.ts:1689-1748`、`SkillsView.vue`）、旧 `skill/**` | P1；依赖动态工具集 |
| Agents | Agent Profile、运行记录、异步 run/取消/历史、模型/工具配置、可见性 | `/v1/agents*`（`index.ts:458-492`、`AgentsView.vue`） | P1；依赖 Models/动态工具集 |
| Plugins/MCP | MCP 配置/密钥、stdio/http 传输、工具适配、进程生命周期、allowlist/OAuth | `/v1/plugins*`（`PluginsView.vue`、`plugins.ts`）、旧 `mcp/**`、`plugins/**` | P2；安全高风险 |
| Market | Source/Index/Entry/Version/Install/Trust；下载与安装事务；安装后注册 | `/v1/market*`（`market.ts:171-318`）、旧 market Go/Python | P2；依赖 Plugins/Skills/Agents |
| Media/Upload | 媒体表/存储/文件夹/标签、multipart 上传、签名 URL、预览/缩略图、删除/复制/移动 | `/v1/media*`、`/v1/uploads`、`MediaView.vue`、`index.ts:991-1054,1579`、旧 `media/**` | P2（上传基础尽早）；Chat/Knowledge/Profile 共用 |
| Notifications | 通知表、读/已读/删、未读数；系统生产者与幂等 | `/v1/notifications*`（`notifications.ts`）；旧仅读/标已读，无创建 HTTP | P1/P2；生产者待确认 |
| API Keys | 用户 API key 一次性创建/列表/吊销；管理员 LLM 密钥池分开 | `/v1/api-keys*`（`userApiKeys.ts`）、`/v1/admin/api-keys*`（`admin.ts:600-623`） | P1-P2；关联 Profile/Models |
| Admin/审计/分享/Personas/指标 | audit 表/写入/查询/导出，share、persona、monitor 指标与历史，retention 等 | `routes_admin.go` 全文、`admin.ts`；旧 14 子页（PRD 1013-1016） | P2-P3；先审计与用户 |

### 5.2 去重规则（必须由 lead/集成 owner 固定）

1. **只保留一套会话 API**：`/v1/sessions`；不要恢复 `/v1/conversations`、`/v1/agent/submit` 或 `/submit`。
2. **只保留一套资源/安装/工具链**：Market 安装的 Agent/Skill/Plugin 都落到统一的资源注册与安装/信任层，不能每种 kind 一套安装器；Skills/Agents/Plugins 都通过同一个“按会话动态工具集”进入 AgentRuntime。
3. **共享基础设施**：Knowledge/Memory 使用同一检索/嵌入存储与任务框架；Home/Billing/Admin 使用同一 usage 聚合与价格表；Chat/KB/Profile/Media 使用同一上传/签名资产层；Models 是 Chat/Agents/Billing/Admin 的模型来源。
4. **模型/凭据分离**：用户 API key（`/v1/api-keys`）是网关访问凭证；Provider/LLM 密钥池（`/v1/admin/api-keys` 或新 models secret）是上游调用凭证，不能复用同一张表/同一 UI 文案。
5. **通知只由系统产生**：不能加客户端创建入口；需要真实生产者才开放页面展示效果。

## 6. “伪造完成”的红线清单

以下是目前看起来“有页面/有按钮/有测试”但不能对外宣称完成的点；验收人和下一波 agent 必须把它们当作硬红灯：

1. **12 个页面只是 `empty_page` 的 `PagePreview`**（`shell.rs:2914-2945`）；任何“16 页已支持”的表述都错。
2. **Workbench 只是骨架条 + `PagePreview`**（`shell.rs:2766-2818`）；没有文件树、编辑、保存、Git、终端或任何 client 调用。
3. **Chat 无 client 时的静态页**（`shell.rs:1186-1266`）只是样式，附件/发送不是可点击真实动作；不能截图当“Chat 已接线”。
4. **主题/语言仅在内存**（`shell.rs:220-247,2822-2912`）；刷新/重启后恢复默认，不能宣称“设置已保存/可持久化”。
5. **Home 的“最近会话”依赖 Chat hydration Ready**（`shell.rs:1082-1085`）；没有 Home 自己的加载/错误/空态，不能宣称 Home 已完成。
6. **Chat 的纯文本渲染**（`shell.rs:1682` 起）不是最终 DSH 消息体验；无 Markdown/代码高亮/附件不能算视觉或功能 parity。
7. **会话管理缺 UI/API**：`delete_session`、`login`、`logout` 虽有 trait 实现，UI 不调用；重命名/归档没有路由。不能用“client 有方法”证明页面已接线。
8. **Admin 对所有用户可见**（`shell.rs:51`），但没有任何 admin 路由与界面门控；不能把“导航里有 Admin”说成管理后台已实现。
9. **Settings 展示的旧设置项/未来设置项（2FA、OS、组件、更新等）若只是静态卡片**，严禁标为已支持；只在“不支持”时显示明确原因。
10. **Plugin/Market 未实现 MCP/安装前不能有可用按钮**；如果只能列出配置，必须明确“尚未支持启用/安装/调用”，不能出现连接成功绿点或安装成功 toast。
11. **Notifications 不允许 seed 演示数据/支付通知**（旧 `notifications.ts:4-15` 明确无创建 HTTP；旧支付类文案无生产者）。没有真实系统事件时只能显示空的真实列表。
12. **Billing 不允许前端估算/硬编码价格**；没有价格时不能显示金额/节省/预算，只能显示真实 token 或明确“未配置价格”。
13. **Models 不允许把 env 单 Provider 说成“模型管理完成”**；不支持 Anthropic/Responses 的协议不能出现在可选列表；密钥不能回显。
14. **Workbench 写入不能绕过路径守卫/大小限制/审计**（engine `workspace.rs:29-42,349-410`）；保存成功提示必须有真实磁盘写入结果/失败返回。
15. **测试通过/截图通过都不是页面接线证明**：`FakeClient` 单测（`chat.rs:2335`、`shell.rs:3276`）只能证明状态机；必须有真实 gateway/store（最好真窗口/真浏览器）E2E，并核对数据库/文件。
16. **不要用旧 `/v1/conversations` 或 `/submit` 重新补功能以图快**；那会引入第二套会话/事件实现，违背“单一真实链路”。
17. **“命令面板覆盖全部命令”不成立**：当前只过滤导航（`shell.rs:309-335`）；不得在文档/验收里写已覆盖新会话/切模型/工作台命令。
18. **键盘/无障碍未验收**：导航/主题等 div 按钮没有显式 Enter/Space 激活（`shell.rs:976-999,2828-2857`）；不能在真实窗口验收前宣称满足 DSH 键盘/无障碍门槛。

## 7. 下两波 agent 分工建议（文件不冲突）

前提：基础组件/AppFrame 波次（阶段 2/3/4）先冻结组件 API 与页面框架；若 `shell.rs` 尚未拆成 `pages/*`，先由 **shell owner** 拆分，页面 agent 只新建自己文件。所有新增接口的公共注册点（下表“共享 owner 文件”）只允许一个 owner 修改。

### 建议共享 owner（贯穿两波，不按页面切）

- **API 集成 owner**：`chiron-client/src/{client,protocol,http,wasm,lib}.rs`、`chiron-gateway/src/{router,lib}.rs`、`chiron-store/src/{migrations.rs,schema*.sql,model.rs}`、`chiron-ui/src/{shell.rs,lib.rs}`（或拆分后的应用入口）。只做“接口契约 + 注册 + 迁移 + DI”，不实现具体页面，避免多人改同一文件冲突。
- **基础组件 owner**：`chiron-ui/src/components/*`、`icons.rs`、`dsh_tokens/dsh_theme` 公共组件 API；页面 agent 只消费，不改公共组件。
- **Engine 公共 owner**：`chiron-engine/src/{tool,runtime,provider}.rs` 的动态工具集/Provider 工厂；Skills/Agents/Plugins 共用，不能各改一份。
- **UI 测试/集成 owner**：跨页面 state tests、真实 gateway/client E2E、截图基线；在各页面功能稳定后收口。

### 波 3（下一波）：先补“入口 + 可共享数据层 + 独立重页”

| 组 | 页面/交付 | 独占新文件/模块（建议） | 依赖前置 |
| --- | --- | --- | --- |
| G0 集成 owner | client/gateway/store 公共注册、迁移槽、鉴权中间件、动态工具集接口；不要写页面 | 共享 owner 文件；`gateway/src/admin_auth.rs` 等新文件 | 先冻结接口/DTO |
| G1 身份/偏好/通知 | Profile（身份 + logout + 更新）、Settings 持久化、Notifications（无生产者也可先真实空表/读删，生产者另定）、登录/登出 UI | `gateway/src/{profile,notifications}.rs`; `client/src/{profile,notifications}.rs`; `store/src/{profile,notifications}.rs`; `ui/src/pages/{profile,settings,notifications}.rs` + `auth_view.rs` | G0 的 auth/prefs 接口；通知生产者决策 |
| G2 模型与用量 | Models、Billing token 聚合、Home 用量；共用 Model/Provider 表与 usage 聚合 | `engine/src/model_factory.rs`; `gateway/src/{models,usage}.rs`; `client/src/{models,usage}.rs`; `store/src/{models,usage}.rs`; `ui/src/pages/{models,billing,home}.rs` | G0；密钥存储方案；Chat 模型选择接口（可随后） |
| G3 Workbench 起步 | Workbench 文件树 + 只读打开 + 用户保存 + 内容搜索；后续 Git/终端在下一波继续同 owner | `engine/src/workspace_api.rs`（复用 workspace.rs 不重写）; `gateway/src/workspace.rs`; `client/src/workspace.rs`; `ui/src/pages/workbench/*` | G0；项目/权限语义；可在波 3 并行长跑，避免等所有数据域 |

### 波 4（再下一波）：数据域页面，按共享后端成组并行

| 组 | 页面 | 独占新文件/模块（建议） | 依赖 |
| --- | --- | --- | --- |
| G4 检索域 | Knowledge + Memory（共用索引/嵌入/任务） | `store/src/{knowledge,memory}.rs`; `engine/src/{retrieval,embedding,index_jobs}.rs`; `gateway/src/{knowledge,memory}.rs`; `client/src/{knowledge,memory}.rs`; `ui/src/pages/{knowledge,memory}/*` | 上传/任务基础；Provider（Embedding/LLM）；项目 scope |
| G5 能力域 | Skills + Agents（共用 Profile/工具选择）；Plugins 可单列 | `store/src/{skills,agents,plugins}.rs`; `engine/src/{skills,agents,mcp}.rs`; `gateway/src/{skills,agents,plugins}.rs`; `client/src/...`; `ui/src/pages/{skills,agents,plugins}/*` | 动态工具集、Models、Markdown 组件 |
| G6 资源域 | Market + Media（Market 依赖安装/信任；Media 是上传基础） | `store/src/{market,media}.rs`; `gateway/src/{market,media}.rs`; `client/src/{market,media}.rs`; `ui/src/pages/{market,media}/*` | G5 安装/资源注册；上传安全；旧契约 |
| G7 管理域 | Admin 全套（在 G1/G2/G4/G5/G6 数据 API 后收口）；先 Users+Audit+Settings，后 Monitor/Diagnostics 等 | `gateway/src/admin/*.rs`; `client/src/admin.rs`; `store/src/audit.rs`; `ui/src/pages/admin/*` | 所有域 API；审计；部署模式决策 |
| G8 回归/视觉 | AppFrame/Chat 最终视觉、键盘/无障碍、真实桌面/Chrome/Edge E2E、截图 | 仅测试/截图/文档；不改业务公共文件 | G0-G7 稳定 |

并行规则：G4/G5/G6 可在波 4 同时开，但都必须等 G0 的接口/迁移/动态工具集合同；G7 不得在审计与用户 API 前先行；G8 不提前宣称完成。每个组一个 owner 模式：后端/engine 与 UI 各一人，通过预定的 DTO/接口名交付；集成 owner 统一改注册文件并跑真实 E2E。

## 8. 待确认（不写成事实）

1. **Web 的 Workbench 语义**：浏览器是否只能操作服务端项目根，还是也允许本地路径选择/文件系统？在未定前，不能把桌面本地文件按钮原样放进 wasm。
2. **Notifications 的真实生产者**：Rust 目前没有 subagent 失败/share 撤销链；用“恢复 running 回合”“审批等待超时”等哪个作为真实通知来源需产品拍板，且要幂等与权限隔离。
3. **Settings 偏好作用域/存储**：全局 SQLite `settings` vs 按用户/租户 vs Web localStorage；桌面 config 与 Web 不能各自为政。当前 `settings` 无作用域（`schema_v2.sql:44-52`）。
4. **桌面安全能力范围**：2FA/Windows Hello、更新、托盘、通知、快捷键在本次“全部页面”波次是否纳入；当前 `chiron-platform` 只有路径/URL/DPAPI secret/单实例（`platform/src/lib.rs:1-16`），2FA/Hello 未实现。
5. **工作区用户手工写入的审批/审计**：已有 `write_file` 是 Agent 工具且需审批（`workspace.rs:388-410`）；用户编辑器的写入是否同样要求确认、审计、版本；需在实现前定。
6. **团队/多用户功能边界**：Share、Personas、租户/邀请、Admin shares、IM 机器人等旧能力是否属于本次全量范围；PRD 附录 C 列了页面，但 NAV_ITEMS 只列 16 页。未列入 NAV 的 `/welcome`、`/login`、`/invite/:token`、`/change-password`、`/share/:id`、`/s/:token`、`/api-keys`、`/billing/prices`、`/admin/*` 子路由，需要 lead 决定是否作为隐藏/子页一并交付；本审计只在相关行提示，不把它们算作 NAV 的 16 页。
7. **Provider 协议范围**：是否继续只支持 OpenAI-compatible（`openai.rs:18-20`），还是要在本阶段补齐旧栈的 Anthropic/Responses；未定前 Models 不得列出不可用协议。
8. **Memory 抽取/语义检索与 Knowledge 嵌入**：本次是否纳入 LLM 抽取/embedding，还是先词法检索；若仅词法，UI 必须标“关键词”，不得称语义。
9. **Market 安装/信任级别**：哪些资源允许执行、是否要求签名/校验和、是否接入远端可信源；未定前只能做只读目录或纯数据技能/Agent 安装。
10. **旧 SaaS 文案/面板**：计费套餐、支付通知、订阅额度、Redis/Postgres/队列面板等在单机/团队部署的保留边界；不能以旧 locale 存在为由恢复。

## 9. 审计边界与复核方式

- 本报告只依据仓库源码与契约快照；未执行 cargo、构建、真实窗口、真实 gateway E2E 或数据库迁移，所以文中所有“当前可用”均指代码中有实现路径，运行时仍需按各页验收项补真实证据。
- 页面视觉的 DSH 引用是“目标模式”而非像素还原承诺；GPUI 不能等价实现的效果按 `docs/dsh-visual-redesign.md:19-22` 记录降级，且品牌仍为 Chiron（不复用 DSH 品牌资产，`docs/prd-gpui-kit-rewrite.md:577-583`）。
- 任何页面从“占位/部分”转为“真实完成”，至少应满足：真实 API 调用、真实持久化/文件/网络结果、成功与失败都可观察、越权与输入边界被拒、并有真实 gateway/store 的验收记录；只用 FakeClient 单测或静态截图不算。
