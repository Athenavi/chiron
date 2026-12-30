# DSH 全量视觉重构（执行跟踪）

日期：2026-12-30 · 分支：`gpui-kit` · 起点提交：`ea1ba64`

> 用户明确下达的命令：**DSH 全量视觉重构**。已确认的边界：**保留 Chiron 品牌**
> （不复用 DSH 鲸鱼图形/字标），**桌面与 Web 同时推进**，**全部页面真实实现并完整接线**，
> 分多阶段、多 agent 并行交付。本文件是执行跟踪与并行分工基线；**视觉契约**以 DSH 参考实现
> 与本文件为准（与 PRD §7.8 旧 Chiron/zcode-skin/Geist 视觉描述冲突时，以本次用户命令为准），
> 功能、安全与数据契约仍以 [`prd-gpui-kit-rewrite.md`](prd-gpui-kit-rewrite.md) 为准。

## 1. 参考与边界

- 只读参考：`D:\desket\compare\deepseek-harness`（DeepSeek Harness `0.4.1-alpha.1`，`c66d0951`），
  重点为 `ui-theme/src/styles/design-platform.css`、`ui-layout`、`ui-chat`、`ui-sidebar`、`ui-tool`、
  `docs/web-styling.md`、`docs/ui-radius.md`。该克隆**不是 Chiron 依赖**，不随仓库提交、不进入构建。
- 继续单一 Rust/GPUI 体系（`chiron-ui` 同时供桌面与 wasm），**不引入 React/Node 作为第二套 UI 运行时**。
- 保留 Chiron 品牌名与现有品牌图形；不直接复制 DSH 品牌字体、图标资产或源码实现。设计 token 数值、
  版式与交互语言是参照对象。
- GPUI 不能等价实现的效果（`backdrop-filter`、`corner-shape: superellipse`、CSS anchor positioning、
  浏览器原生滚动条皮肤等）必须使用明确降级并列入验收差异，不伪称“像素完全一致”。
- 视觉重构不破坏现有 Chat 状态机、SSE/审批/取消/历史回放、i18n、鉴权与数据安全边界；所有页面动作
  必须接真实 client/gateway/store/engine 能力，已有功能与既有测试保持通过。

## 2. 设计语言摘要

- 基调：低对比中性灰阶 + 大量留白 + 细线（约 0.5px 视觉重量）+ 单一业务蓝；主按钮为单色反白，
  蓝色只用于发送、链接、焦点环、活动 Tab 与运行态。
- 色彩（浅 / 深）：页面 `#FFFFFF` / `#151517`；侧栏 `#F9FAFB` / `#1B1B1C`；层 1/2/3
  `#FFFFFF`×3 / `#232324`、`#2C2C2E`、`#353638`；主文本 `#0F1115` / `#F9FAFB`；次文本
  `#61666B` / `#CFD3D6`；三级 `#81858C` / `#ADB2B8`；业务蓝 `#4176E6` / `#7AAAFF`；
  用户气泡 `#EDF3FE` / `#2C2C2E`；代码背景 `#F9FAFB` / `#1B1B1C`；成功 `#22C55E`、警告
  `#F59E0B`、错误 `#EC1313` / `#F25A5A`；边框使用分级低透明黑/白而非统一 1px 实线。
- 排版：界面使用系统字体栈（品牌字标可继续使用现有品牌资产/字体），正文 14/24，控件与用户消息
  14/22，流程行与工具摘要 13/20–24，小信息 12/18，微型标签 11/14，代码 11/19；界面字重以
  400/500 为主，Markdown 标题才到 600/700。
- 几何：DSH 三栏 AppFrame（Sidebar / Center / 可选 Rightbar）；Sidebar 默认 280、可调 264–420、
  rail 56，`<1024` 折叠、`<768` 抽屉；Header 76；对话内容列约 `clamp(680px, 64%, 880px)`；
  Composer 比内容列宽 32px；用户气泡最大约为内容列 70.2%；流程行 24 高、行间 4；工具详情、
  代码/终端/差异块与菜单使用 12/9 等 DSH 圆角阶梯；模态最大宽 380、圆角 20。
- 组件语言：助手正文与工具/思考默认无边框平铺；工具/思考默认是 DisclosureRow，展开后才显示
  代码/结果块；历史工具卡只读、无审批动作；实时审批改为 Composer 上方警告卡；菜单为圆角浮层，
  主按钮单色、次按钮/ghost 用低透明填充；用线性图标替代 `▾`/`▸` 等字符图标；动效遵循
  `cubic-bezier(0.4,0,0.2,1)` 与 100–300ms 阶梯并尊重 reduced-motion。
- 具体数值最终以 `chiron-ui` 的 token API 与 DSH 源码核对结果为准（见 `tokens.rs` / `theme.rs`
  的实现与测试）。

## 3. 并行阶段与职责

同一文件同一时刻只有一个 owner；跨阶段共享类型先在 design foundation 固定下来。

| 阶段 | 内容 | 主要 owner 文件 | 状态 |
| --- | --- | --- | --- |
| 0 | 基线：DSH 克隆/分析、保留决策、现有 UI/页面/依赖盘点 | 本文件 | 分析完成 |
| 1 | 静态色阶、语义色、明暗主题兼容层、字号/行高/圆角/间距/阴影/动效/布局 token 与守卫测试 | `chiron-ui/src/{tokens.rs,theme.rs,dsh_tokens.rs,dsh_theme.rs}` | 已完成并提交（`84a19a9`） |
| 2 | 基础组件与线性图标：Button/IconButton/Input/Textarea、Menu、Modal、Tooltip、Pill、DisclosureRow、CodeBlock 等 | `chiron-ui/src/components/*`、`icons.rs`、`dsh_icon_data.rs` | 已完成（第二波；组件 API 已冻结） |
| 3 | AppFrame：移除全局标题栏/状态栏，三栏布局、可折叠 Sidebar、Chat 会话区迁入侧栏、Header/Tab、Home Hero | 拆分 `shell.rs` 为 frame/sidebar/header/page 模块 | 代码已迁移（第三波）；Chrome/Edge 基线验收通过（`f5699d3`）；真实桌面窗口视觉/IME 仍待 CUA 授权 |
| 4 | Chat：用户右对齐气泡、助手无边框 Markdown/纯文本、DSH 流程行（thinking/工具/历史卡）、审批警告卡、Composer、统计 pill、流式状态 | 新 `chat_view.rs` / `composer.rs`，保留 `chat.rs` 状态机 | DSH 视觉首版（第三波）+ 助手 Markdown/会话重命名与删除（第四波）；既有 Chat 状态机/SSE/审批/历史回放保持；第四波 E2E 初验完成，2 个 bug 已在 `0b67c2a` 真实 Chrome/Edge 复验通过 |
| 5 | 全部页面真实实现并完整接线：Home、Workbench、Knowledge、Memory、Skills、Agents、Plugins、Market、Media、Notifications、Billing、Models、Profile、Settings、Admin 等；逐页盘点所需后端能力与真实动作 | 新页面模块、`chiron-client`/gateway/engine/store 按需 | 第一切片全部落地；第四波补齐 Agents 运行、Profile 改名/改密与 Shell 同步、Notifications 删除/清空、Plugins 工具启停、Models Provider 管理与默认切换、Media 文件上传/图片预览、Chat 会话管理与 Markdown、Market→Skills 缓存刷新；完整 parity 仍未完成 |
| 6 | Web 入口/品牌资源/构建、桌面真实窗口启动修复、Windows 标题栏/托盘/外观与性能 | `chiron-web/**`、`chiron-desktop/**`、`chiron-platform/**` | Web 真实 Chrome/Edge 基线各 16/16 页、9/9 动作通过（`f5699d3`）；wasm 时钟阻断已修；桌面残留单实例锁自动恢复（本轮）；真实桌面窗口视觉/IME 仍待 CUA 授权 |
| 7 | 回归与验收：单测/组件测试/wasm/桌面真实启动/Chrome+Edge E2E、截图对照、差异清单、文档与提交 | 全部 | 全 workspace **1361 passed / 0 failed / 17 ignored（91 个测试结果套件）**，UI **424 passed**；fmt、全 workspace clippy（`-D warnings`）、rustdoc（`-D warnings`）、client+web wasm 通过；`f5699d3` 基线、`5d8c655` 第四波（各 16/16 页、90/90 技术动作；功能 64通过/4失败/8未覆盖）与 `bd7c262` 阻断/`0b67c2a` 修复复验（各 16/16 页、18/18 技术期望、10/10 功能断言；0 错误）均已入库；真实桌面窗口验收待做 |

### 第一波（2026-12-30，已完成并提交 `84a19a9`）

1. `dsh-theme-foundation`：tokens/theme 基础，保持现有 `ChironTheme` API 兼容并让现有 shell 采用
   DSH 颜色；不改 shell/chat 渲染。交付 `dsh_tokens.rs`（82 项静态色、27 个排版角色、圆角/间距/
   动效/阴影/布局常量、`DSH_GPUI_GAPS`）与 `dsh_theme.rs`（`DshTheme`/`DshPalette`，111 个分组
   语义色；`DSH_LIGHT`/`DSH_DARK`/`compat_theme`），`ChironTheme` 23 字段由 DSH 主题映射派生。
   UI 单测 143→163（新增 20），fmt/clippy/wasm check 通过。可访问性偏离（DSH 浅色 link/success/warning/
   error 及 caption 的非正文 AA 问题、`accessible.*` 扩展）已写入 `dsh_theme.rs` 文档与测试，未降低旧门槛。
2. `desktop-runtime-fix`：修复 GPUI 主线程无 Tokio runtime 时真实客户端首次 hydration 的
   `no reactor running` panic，并用临时配置真实启动桌面窗口验证。新增 `ui_runtime.rs`，用专用
   2 worker Tokio runtime 的 `block_on` 包住 GPUI 事件循环；desktop 单测 22→26；真实 debug 启动中
   `POST /v1/auth/session` 与 `GET /v1/sessions` 均 200、窗口标题 Chiron、`Responding` 且 stderr 无 panic，
   单实例与关闭日志正常。CUA 访问审批超时，因此**未取得真实窗口截图/未做窗口内点击确认**。
   当前 `chiron-ui` 的客户端 future 均在 GPUI 前景 `cx.spawn` 中轮询；若未来迁到 `background_spawn`
   或自建线程，需要另行给这些线程进入 Tokio context。

公共 API 契约（下一波必须直接消费，不再复制 DSH CSS 数值）：

- 颜色：`chiron_ui::DSH_LIGHT` / `DSH_DARK`、`DshTheme { name, mode, palette }`、`DshPalette` 分组
  `bg/label/border/state/button/interactive/mask/scrollbar/markdown/accessible`；正文/状态文本优先
  `label.primary` / `label.secondary` / `accessible.*`，焦点与图形用 `state.business_primary`，
  半透明边框/悬停用 `palette.border.*` / `palette.interactive.*`（须用保留 alpha 的 `rgba()` 渲染）。
- 几何/排版/动效：`dsh_tokens::DSH_TYPE_*`、`DSH_RADIUS_*`、`DSH_SPACE_*`、`DSH_DURATION_*_MS`、
  `DSH_EASE_IN_OUT`、`elevation_layers`、`DSH_SIDEBAR_*` / `DSH_HEADER_*` 等布局常量。
- 兼容：`ChironTheme` 的 23 字段与 `ThemeName` 变体保持；`theme.rs` 的 `color_u32()` 兼容路径会丢弃
  alpha，新组件不要复用它。

### 第二波（2026-12-30，已完成并纳入本次提交）

- `dsh-base-components`：阶段 2 完成。`components/` 提供 Button/IconButton、Badge/Pill、Input/Textarea/
  Composer、DisclosureRow、CodeBlock、Tooltip、Menu、Modal 及共享样式辅助；`icons.rs` +
  `dsh_icon_data.rs` 提供 69 个内嵌 Lucide 语义图标（不依赖外部资产/CDN）。组件复用 gpui-kit 的
  真实 Input/Textarea 与 SVG 图标渲染，显式消费 `DshPalette`，不绑定旧 `color_u32`（避免丢 alpha）。
  未改 shell/chat 渲染；本波新增 36 项 UI 测试，UI 测试 163→199，fmt/clippy/wasm check 通过。
  尚未做的真实窗口 GPUI 烟测（需 `gpui-kit/test-support`）与过渡动画/背景模糊等差异已记录在报告。
- `api-preferences-sessions`：公共后端 P0 完成。SQLite schema v4→v5 新增按 `(tenant_id, user_id)` 的
  `user_preferences` 表（与全局 settings 分离；值 JSON 限量 1024B、theme/language CHECK 约束，默认
  `chiron-dark` + `zh-CN`）；新增 `GET/PUT /v1/preferences`（分别需 chat:read/chat:write，401/403/400/
  413/500 语义完整）和 `PATCH /v1/sessions/{id}` 重命名（只接受 title，trim、200 字符上限、跨用户/租户
  404）；新增 native+wasm `get_preferences`/`save_preferences`/`rename_session` 及 DTO/常量。CORS 预检
  允许 Authorization、Content-Type、Cache-Control、Last-Event-ID（root 在集成时补上后两项并加测试）。
  全套 790 passed / 0 failed；UI 两个测试替身由 root 补实现，页面尚未消费这些 API。
- `dsh-page-wiring-audit`（已完成，只读报告）：[`reports/dsh-page-wiring-audit.md`](../reports/dsh-page-wiring-audit.md)
  逐页核对 16 个 NAV 页面、现有 client/gateway/store 能力、旧契约语义、18 条“伪造完成”红线和
  后续 G0–G8 分组建议。审计时关键事实：仅 Chat 有真实主链，Home/Settings 部分真实，Workbench 与其余
  12 页占位；没有登录界面、偏好不持久化、会话管理/模型管理/各领域后端缺失，client 两端无 multipart
  （其中偏好持久化与会话重命名后端已由第二波补上，UI 与其他领域仍待做）。

### 第三波（2026-12-30，已完成）

- **Shell/Chat**：AppFrame、Header、Sidebar（280/56 展开/rail 与分组导航）、会话侧栏、Chat 气泡/无边框
  助手/过程行/审批警告/R20 Composer/Usage pill 的 DSH 视觉首版落盘；保留 ChatState 状态机、SSE、审批、
  取消与历史工具回放语义。当前没有新增独立视觉验收结论。
- **数据与 API**：SQLite schema 从 v5 追加至 v12：v6 `notifications`、v7 `memories`、v8 `knowledge_*`、
  v9 `skills`、v10 `agents`、v11 `audit_events`、v12 `media_assets`；迁移只追加、旧数据保留。前端接入了
  真实账户/偏好/用量/会话/模型探活/工作区只读/通知/知识/记忆/技能/Agent/插件清单/本地市场/媒体/用户与
  审计/登录等能力；每页真实边界见 §4.1。
- **接线**：PageHost 的 16 个槽位全部接入——Home、Settings、Workbench、Profile、Billing、Models、
  Notifications、Knowledge、Memory、Skills、Agents、Plugins、Market、Admin、Media、Login；Chat 内建。
  各页支持 Shell 主题/语言同步、401 认证回退与页面卸载清理。
- **验证**：`cargo test --workspace` **1177 passed / 0 failed / 18 ignored**（77 个测试套件）；
  `cargo test -p chiron-ui --lib` **379 passed**；`cargo fmt --all -- --check` 与
  `cargo check -p chiron-web --target wasm32-unknown-unknown` 通过。UI/部分 crate 的 clippy 已通过；
  全 workspace clippy 通过（`cargo clippy --workspace --all-targets -- -D warnings`）。
  **真实 Chrome/Edge 与桌面窗口视觉/交互验收尚未完成，不能宣称已通过。**
- **后续**：真实浏览器/桌面验收；逐页完成 §4.1 列出的 parity 缺口；重做/清理 PRD 冗余与旧栈 B2–B7
  仍需继续。不得以 FakeClient 单测、空表、假 Toast、静态截图或占位页冒充实装完成。

### 第四波（2026-12-30，代码与门禁完成）

- **浏览器阻断修复与基线**：真实 E2E 发现 Home 在 wasm 上调用 `SystemTime::now()` 直接 trap、整页空白；
  `ca7f142` 将 Home/Billing 的浏览器时钟改为 `js_sys::Date::now()`，`f5699d3` 补记锁文件。干净 worktree
  重建的 release wasm 在 Chrome 153/Edge 159 各 **16/16 页、9/9 真实动作**通过，0 `console.error`/
  异常/非预期 HTTP 错误，并完成 Profile 退出 → LoginPage 本地 owner 登录 → Chat 发送链路；60 张
  截图、逐页 JSON 和本文 §4.2 的已知问题见 [`reports/dsh-visual-e2e.md`](../reports/dsh-visual-e2e.md)。
  此前阻断证据保存在 `reports/dsh-visual-e2e-wasm-clock-blocker.*`。
- **Chat**：真实会话重命名/删除（PATCH/DELETE、单飞、当前会话处理、删除当前运行中/待审批会话的保护）；
  助手正文改为真实 gpui-base `TextView::markdown`（标题/列表/表格/代码块/链接/引用），禁用 raw HTML，
  只保留 http/https 链接，不发起远程图片请求；代码高亮暂关闭。第四波 E2E 初验完成，2 个 bug 已在 `0b67c2a` 真实 Chrome/Edge 复验通过。
- **Profile**：真实显示名修改（`PATCH /v1/auth/profile`）与改密（`POST /v1/auth/password`，Argon2id；
  保留当前令牌、吊销该用户其他令牌；无口令账号经当前会话认证后可首设）；成功事件
  `ProfileEvent::ProfileUpdated` 同步 Shell `auth_user` 与 Chat 用户。未做邮箱/用户名修改、2FA、
  Windows Hello、API keys。
- **Notifications**：真实删除单条、清空已读、清空全部（tenant+user 作用域；`DELETE /v1/notifications/{id}`、
  `POST .../clear-read|clear-all`），两步确认、忙碌与真实重新拉取、徽标同步；无会话跳转/推送。
- **Plugins**：SQLite **v13** `tool_preferences`；每用户真实启用/停用
  （`PUT /v1/plugins/tools/{name}`），Agent 回合开始时过滤工具，模型强制调用已停用工具也由执行层
  拒绝；无 MCP/外部安装/OAuth。
- **Models**：SQLite **v14** 部署级 `model_providers`；owner/admin 可 CRUD/探活/设默认，密钥只保存
  `api_key_env` 环境变量名（无明文字段，拒绝看起来像密钥的值），每个 Provider 有 models/default_model；
  Chat/Agent 回合开始时解析默认 Provider，失败时 fallback env 或 fail-closed；stub 集成测试证明切换
  默认后下一回合真实请求新 Provider 与新模型并在 `turns.model` 落实际模型。尚未做 UI 录入密钥/
  加密存储/密钥池/轮换、会话级模型选择、上游模型发现、Provider 审计与独立平台 owner 闸门（当前
  部署级管理由 `admin:write` 控制，多租户团队落地前须收窄）。
- **Media**：桌面真实 gpui 文件对话框与 Web 真实 `<input type=file>`；PNG/JPEG/WebP/GIF 与 UTF-8 文本
  嗅探、512 KiB 上限、真实二进制上传与图片预览；媒体路由独立请求体上限 707,144 B，其他路由仍 64 KiB；
  无列表缩略图/拖拽/原图另存/签名 URL/文件夹标签/分块。
- **Agents**：UI 对已启用 Profile 发起真实同步 one-shot（`POST /v1/agents/{id}/run`），消息 ≤48 KiB、
  单飞、真实结果与错误分类；无异步/取消/历史；model/tools 仍只保存不生效。
- **Market → Skills**：安装成功发 `MarketEvent::SkillsChanged`，PageHost 标记 `skills_stale` 并在
  Skills 下次激活时消费一次、真实重新拉取；避免隐藏页请求与渲染循环；第四波 E2E 已验证 2→3 条且手动刷新无循环。
- **启动可靠性**：过崩溃残留的单实例锁已清理；本轮为桌面补自动安全恢复（仅对已确认死亡/PID 复用/
  可证明无持有者的锁清删重试，活锁不抢）；最终测试与构建结果见 §6。
- **文档/旧栈**：PRD 已重写精简为 v1.2，overhand 交接稿已重写为当前接手稿；
  旧栈 B2–B6 仍受 parity 门禁限制，未删除；[旧栈退役就绪盘点](../reports/legacy-retirement-readiness.md)
  结论为 B2–B6 全部未达门禁、当前无可安全删除项。全 workspace 与门禁数字见 §6；第四波 Chrome/Edge E2E 初验已完成，桌面验收待完成。

### 配置统一第一波（2026-12-31，代码与门禁完成）

- **后端配置**：gateway/store 新增类型化运行时设置，经 `GET /v1/admin/settings` /
  `PUT /v1/admin/settings/{key}` 管理，当前 10 个白名单键；带 revision/CAS、RBAC、审计，复用
  settings/audit 表（无迁移）。`local_bootstrap`、`turn_timeout_secs`、SSE heartbeat 与登录限流
  可热更新；body/request timeout/CORS 标记需重启。CLI 新增 `--config <FILE>`；旧 `CHIRON_GATEWAY_*`
  作为显式 deprecation override（不再静默忽略），10 个路由路径 env 收回契约；
  `CHIRON_GATEWAY_LOCAL_BOOTSTRAP=false` 已由真实 CLI 子进程验证可禁用本地 owner 登录。
- **Provider/Agent 去 env**：CLI 与桌面始终注入 AgentService；无 env 时由数据库默认 Provider 驱动，
  无可用 Provider 时创建回合前返回 503；`GET /v1/models` 与回合解析同源。无 env + SQLite keyless
  DB Provider 的模型列表/回合集成测试通过。带密钥 Provider 仍只支持 `apiKeyEnv`；DPAPI
  `credential_ref` 只在桌面 provider_fallback 路径接入，registry 待接。
- **桌面/平台**：`config.json` schema v2（类型化、原子写、损坏备份、旧 v1 迁移、legacy env 显式警告）；
  正常桌面 0 个必需自定义 env，仅可选 `CHIRON_CONFIG_PATH`/`CHIRON_DATA_DIR` bootstrap。启动重试
  与关闭有界；stderr/文件/启动失败日志；remote 配置校验通过时仍明确报“未启用”，不假装已连接。
- **客户端**：`ClientEndpoint`/`ClientTransportPolicy`；请求 30s、回合/Agent 330s、错误体 64KiB、
  SSE event 1MiB、idle 45s、重连指数退避+抖动 max 5 并尊重 `retry:`；非回环明文 HTTP 默认拒绝
  （显式 opt-in，不关闭 TLS 校验）；消息 48KiB 共享常量。
- **UI 与 E2E 修复**：主题/语言顶栏/侧栏切换统一走 Preferences 保存状态机，默认主题/语言单一来源；
  Memory 限额复用 client 常量、Admin/Settings 过期声明修正；Agents 新建会话成功后真实刷新 Chat
  会话列表；暗色 Markdown 表格使用 DSH 主题背景/文字/边框。两个 E2E bug 已加单测，并在 `0b67c2a` 真实 Chrome/Edge 复验通过。
- **验证**：全 workspace **1319 passed / 0 failed / 17 ignored（83 个测试结果套件）**，UI **423 passed**；
  fmt、全 workspace clippy、rustdoc、client+web wasm 通过。第四波 E2E 在 `5d8c655` 上完成并入库：
  Chrome/Edge 各 16/16 基线页、90/90 技术动作；功能/UI 断言 64通过/4失败/8未覆盖。`bd7c262` 复验发现
  Chat SSE seed wasm trap 后，`0b67c2a` 热修复验通过：Chrome/Edge 各 16/16 页、18/18 技术期望、
  10/10 功能断言通过，0 console/JS/HTTP/401 错误；[第四波 E2E](../reports/dsh-visual-e2e-fourth-wave.md)、
  [修复复验](../reports/dsh-visual-e2e-fourth-wave-fixes.md)。
- **未完成/下一阶段**：Remote 运行时/cloud 设备桥/CUA（`chiron-server` 第一切片已落，见下节）；桌面更新
  UI/调用、delta 生成/应用、真实安装/升级/回滚；网关 Provider 注册表 DPAPI `credential_ref`；
  token 持久化；UI local-owner 登录隐藏（缺 capabilities API）；桌面窗口/IME/CUA 真实验收。

### 生产服务端与发布基础第一切片（2026-12-31，代码与定向验证完成）

- **chiron-server（新 crate/binary，22 tests）**：真实 HTTP/SQLite 服务端第一切片；`GET /healthz`、
  `GET /v1/meta`（服务端/协议版本、真实 features/认证方式）、`GET /v1/client/config`（需 chat:read，
  含 limits/features/CSP/设备桥与 CUA 能力/兼容性/revision），复用共享 gateway 的 auth/sessions/
  messages/turns/admin/provider APIs；`init-admin` 仅从指定环境变量读取口令，保存 Argon2id 哈希并写审计，
  无默认管理员、无 local-owner 免密 bootstrap（持久化 true 也会被启动时强制修复且运行时禁止重开）；
  非回环需显式允许 + reverse_proxy TLS；设备桥/WS 与 CUA 接口目前明确 501 占位，不会签发 ticket 或
  启动 cua-driver。PostgreSQL/多租户/Web UI 尚未实现。
- **chiron-update（新 crate，18 tests）**：workspace 版本 `2.270101.1`；PE 版本 `2.27.101.1`；
  固定自签 RSA-3072 证书指纹（SHA-256 `835fdb22…9efb9`）的 RSA/SHA-256 签名更新清单；仅从固定
  GitHub stable manifest URL 检查、防降级；流式下载 + size/SHA-256 校验 + atomic rename；真实离线
  apply/回滚；固定证书 Authenticode 验证工具。NSIS 每用户安装器、GitHub 草稿 Release workflow
  （旧 V2 tag 触发收窄）、新数据根 `%APPDATA%\Chiron\v2`（不读/迁移旧 Electron 数据）与许可文件
  stage/安装/payload 校验已通过本地 dry-run；主要报告见 [发布 P0+P1](../reports/production-release-update-p0-p1.md)、
  [许可证审查](../reports/production-release-licenses.md)。
- **验证**：新增 22+18 项测试并入全 workspace 门禁；合并后 **1361 passed / 0 failed / 17 ignored
  （91 个测试结果套件）**，UI **424 passed**；fmt/clippy/rustdoc/client+web wasm 通过。
- **未完成**：桌面更新 UI/启动检查/确认下载/调用 updater；delta 生成/下载选择/应用与完整健康回滚；
  桌面 cloud 模式/DPAPI token；服务端设备桥/WS、Ed25519 身份/票据、CUA 同意与 cua-driver MCP；
  真实 tag/Release/安装/升级/回滚/Secrets；`cms`/`asn1-rs-impl` 缺 LICENSE 文件、NSIS 版本固定与
  全量依赖许可证审计；当前 0b67c2a E2E 尚未覆盖版本 About/许可/服务器集成后的最终 UI 改动。

## 4. 当前已知阻塞/缺口

### 4.1 页面能力快照（第四波后）

下表只记录已核对的能力与明确限制；页面视觉细节仍待真实窗口/浏览器确认。实现以各页面源码与
[`reports/dsh-page-wiring-audit.md`](../reports/dsh-page-wiring-audit.md) 之后的实际契约为准。

| 页面 | 已接真实能力 | 明确未完成/限制 |
| --- | --- | --- |
| Chat | 真实会话/消息、SSE text/thinking、工具卡/审批/取消/历史回放、Token usage、DSH 视觉首版；会话重命名/删除；助手 Markdown（标题/列表/表格/代码块/链接；raw HTML 禁用、不请求远程图片） | 附件；Markdown 语法高亮关闭；Token 用量不持久化；待审批中刷新/重启恢复；并行工具、审批超时/重试、断流恢复；新功能浏览器验收/桌面视觉/IME |
| Home | 当前用户、真实最近会话、创建会话、真实 usage 摘要 | 更丰富的首页工作台/模型分布等；视觉验收 |
| Settings | 服务端偏好（主题/语言）真实读写并即时生效；真实账户只读摘要 | 2FA、快捷键、Provider/API 地址等无真实后端的设置未做 |
| Profile | 真实身份/偏好/logout；真实显示名修改；首设/改密（Argon2id，保留当前令牌、吊销其他令牌）；成功事件同步 Shell 与 Chat 用户 | 邮箱/用户名修改、2FA、Windows Hello、API keys、设备列表/删账号未做；设置密码后回环 local bootstrap 仍可用（既有行为） |
| Billing | 真实 usage 聚合、范围筛选、状态/模型/UTC 日分桶 | 价格/成本/预算/付款/导出未做；无价格时明确提示 |
| Models | 真实当前 Provider 信息/探活；部署级多 Provider CRUD/启停/设默认/单 Provider 探活；密钥仅以环境变量名引用；每个 Chat/Agent 回合开始时解析默认 Provider，`turns.model` 落实际模型；stub 切换测试 | UI 录入密钥/加密存储/密钥池/轮换、会话级/按 Agent 模型选择、上游模型发现、Provider 审计、独立平台 owner 闸门未做；Provider 管理当前由 `admin:write` 控制，多租户前须收窄 |
| Workbench | 受守卫工作区真实只读文件树 + 文本预览 | 编辑/保存、搜索、Git、终端；工作区为部署级共享而非按用户隔离 |
| Notifications | DB 通知（`turn_failed`/`turn_interrupted` 真实生产者）、分页、未读、标已读、全部已读；真实删除单条、清空已读、清空全部（两步确认、真实重拉、徽标同步） | 无创建通知 API、无推送、无通知卡片点击跳转会话；支付/演示类通知不恢复 |
| Knowledge | 真实 KB/文档 CRUD、分页、关键词搜索 | 上传/解析、embedding/向量、引用、分享/权限；仅关键词检索 |
| Memory | 真实手动记忆 CRUD（用户/会话范围、类型/标签）、关键词检索、purge | LLM 自动抽取/摘要、embedding/向量、冲突整理、保留策略 |
| Skills | 真实技能 CRUD/搜索/启停；已启用技能作为临时 System 上下文注入 Agent 回合 | 安装/发现/升级、动态工具注入、MCP、沙箱执行；仅关键词 |
| Agents | 真实 Agent Profile CRUD/搜索/启停/删除；instructions 注入 Agent 回合；UI 提供真实同步 one-shot 运行入口（`POST /v1/agents/{id}/run`，消息 ≤48 KiB，单飞，真实结果/错误分类） | 无异步 run/取消/历史；model/tools 仅保存不生效；共享/复制/导入导出未做；运行一次性，不绑定后续 Chat 会话 |
| Plugins | 运行时工具清单与 Provider 安全信息；按用户真实启用/停用工具（schema v13 `tool_preferences`）；Agent 回合开始时过滤并纵深拒绝已停用工具 | MCP/stdio+HTTP、外部插件安装/卸载、OAuth、allowlist、动态注册、按会话/Agent 工具集未做；直接调用引擎 AgentRuntime 不套用网关偏好 |
| Market | 服务端本地 JSON 索引目录、搜索/分页；可安装纯数据 Skill 到当前用户 Skills；安装成功发 `SkillsChanged`，Skills 缓存在下次激活时失效并真实重新拉取（§6） | 远程 HTTP 源、来源 CRUD、插件/Agent/代码安装、下载/升级/卸载、签名信任；已装 Skill 的 source 仍为 manual；缓存修复待最终浏览器复验 |
| Media | SQLite v12 + 磁盘真实存储、元数据/列表/详情/内容/删除、鉴权隔离；桌面 gpui 文件对话框与 Web `<input type=file>`；PNG/JPEG/WebP/GIF/UTF-8 文本嗅探、真实二进制上传（≤512 KiB）、真实图片预览；媒体路由独立 body 上限 707,144 B（其他路由 64 KiB） | 列表缩略图、拖拽、原图另存、签名 URL、文件夹/标签/移动/复制/分享、分块上传未做；仅 text/plain 与四种图片支持；真实窗口/浏览器图片渲染验收待做 |
| Admin | 服务端 owner/admin RBAC；真实用户列表/搜索/角色修改（同事务写审计）与审计分页；UI Users/Audit | 其他管理分区（Monitor/Queue/Cache/Diagnostics/Settings/Providers/Shares/Personas/DataStores 等）未做且明确标注；审计只覆盖角色修改；用户删除/禁用/邀请/重置口令未做 |
| Login | 真实口令登录、本机 local owner 免密登录（`bootstrap_local`）、会话检查/logout、错误分类、防重复提交；401 流程接入 Shell | 找回密码/2FA 等未做；本机登录仅适用于回环，服务器禁用时会如实报错 |

### 4.2 关键待办

- **第四波 E2E 已完成；两个 bug 修复已在 0b67c2a 复验通过**：`f5699d3` 基线各 16/16 页、9/9 动作通过；
  `5d8c655` 第四波 Chrome 153/Edge 159 各 16/16 基线页、90/90 技术动作通过；功能/UI 断言 64通过/4失败/8未覆盖；
  [第四波 E2E](../reports/dsh-visual-e2e-fourth-wave.md)。`bd7c262` 复验发现 Chat SSE seed 的 wasm 时钟
  trap 后，`0b67c2a` 热修在 clean worktree 复验：Chrome/Edge 各 16/16 页、18/18 技术期望、10/10 功能断言
  通过，0 console/JS/HTTP/401 错误；[修复复验](../reports/dsh-visual-e2e-fourth-wave-fixes.md)。真实桌面
  窗口截图/点击/IME 仍因 CUA 授权超时未验收。
- **已知浏览器发现**：`f5699d3` 基线的 Skills 缓存 bug 已在 `5d8c655` 复验通过（安装后 2→3 条，手动
  刷新无循环）。`5d8c655` 第四波 E2E 新确认：Agents 新建会话需 reload 才进 Chat 列表、暗色 Markdown
  表格白底浅字；两者已修复并在 `0b67c2a` 真实 Chrome/Edge 复验通过。Settings 阿拉伯语名称缺字（字体/回退待修；
  `ar` RTL 未覆盖）、首载/reload 并发两次 local owner bootstrap、Chrome 登出 204 的 CDP 遥测差异仍存在。
- **会话/安全边界**：本地 owner 免密 bootstrap 默认开启，已可通过类型化运行时设置 `local_bootstrap`
  （热更新）或旧 env 覆盖关闭；桌面 UI 尚未暴露此开关。模型 Provider 注册表为部署级，当前由
  `admin:write` 管理，多租户团队落地前需平台 owner 闸门/审计；Provider 密钥仍仅支持环境变量名引用
  （桌面 fallback 已接 DPAPI `credential_ref`）。settings 无 tenant 维，团队前需收窄。
- **完整 parity**：§4.1 的“明确未完成/限制”仍需逐页补齐；不得把“第一切片”写成“页面完成”。重点
  包括 MCP/外部插件、Chat 附件/Token 持久化/审批恢复/断流恢复、Workbench 编辑/搜索/Git/终端、
  Knowledge 上传与向量检索、Memory 自动抽取、Admin 其余分区、Billing 价格/预算/导出、Agents
  异步/历史、Market 远程源与插件/Agent 安装、密钥池/会话模型选择、Profile 2FA/API keys。
- **测试环境**：全量构建曾在高内存压力下出现缓存/分配异常；并行时限制 job 数，最终以单次干净全量
  回归为准。合并 server/release 后全 workspace 已复跑：**1361 passed / 0 failed / 17 ignored**，
  UI **424 passed**（见 §6）。
- **服务端/发布基础**：`chiron-server` 与 `chiron-update` 第一切片已落盘并通过定向/全量门禁；版本
  `2.270101.1`、新数据根、自签证书固定信任、NSIS/workflow/许可校验已做本地 dry-run。尚未接入桌面
  更新 UI/调用与 delta、cloud/设备桥/CUA、真实 Release/安装/升级/回滚/Secrets。当前 HEAD 的版本/
  About/许可变更超出 `0b67c2a` E2E 覆盖，最终浏览器/真机验收待下一波。
- **文档/旧栈**：PRD 已重写精简（v1.2），overhand 交接稿已重写；旧栈 B2–B6 仍受 PRD §11
  parity/灰度门禁限制，未删除；[退役就绪盘点](../reports/legacy-retirement-readiness.md) 结论是
  B2–B6 全部未达门禁、暂无可安全删除项（4 个卫生候补仅记录）；B7 待门禁满足后收尾。

## 5. 验收门槛（逐阶段累计）

1. Token/主题：浅/深字段齐全、对比度与映射测试通过；后续页面不再直接使用旧 Chiron 蓝/青绿主色、
   1px 普通卡片边框；不再使用字符箭头作为正式图标。
2. 几何：Sidebar 280/264–420/56 与 1024/768 断点、Header 76、内容列/Composer/气泡宽度、流程行 24、
   工具详情/菜单/Modal 圆角与间距按 DSH 数值核对（GPUI 差异另列）。
3. 视觉：1440×900 Chat 截图与 DSH 参考并排核对；浅/深色、长文本换行、RTL、窄视口、加载/空/错误/
   流式/审批/历史卡状态逐项验收；截图与 JSON 证据入库。
4. 交互：hover/focus/active/disabled/loading、菜单键盘、Modal 焦点、工具展开/收起、复制反馈、
   reduced-motion 正常；既有 Chat 状态机、审批/停止/历史回放、SSE 与 i18n 测试不回归。
5. 页面：每个导航页有真实 client 调用与可用动作（无占位假数据），未实现的动作必须明确不可用而非
   假成功；后端缺口单独列出，按 PRD 的真实接口补齐并测试。
6. 双端：桌面与 Web 均构建通过；真实桌面窗口启动/hydration 通过；Chrome/Edge 真实 E2E 通过；
   全量测试、fmt、clippy、wasm32 检查与 rustdoc 通过。

## 6. 轮次记录

- 2026-12-30：用户明确 DSH 全量视觉重构命令，确认保留 Chiron 品牌、桌面+Web 同时、全部页面真实
  实现并完整接线。已完成 DSH 源码分析、基线 `ea1ba64`；第一波完成阶段 1（tokens/theme）与桌面
  Tokio runtime 启动修复，全工作区 724 passed / 0 failed（fmt、clippy、web/client wasm check、rustdoc、
  vendor 22 项通过）。尚未开始基础组件、Shell/Chat 渲染改造、全部页面真实接线与最终视觉验收。
- 2026-12-30（第二波进行中）：页面真实接线审计完成（16 页 0 页完整；见审计报告）；启动基础组件/
  图标与偏好持久化/会话重命名两条并行任务。尚未完成任何一个新的真实页面接线，不能宣称页面完成。
- 2026-12-30（第二波完成）：基础组件/图标（UI 199 项测试）与 store schema v5 用户偏好、会话重命名
  API/client 落地；同时补齐 CORS 的 SSE 预检头。全工作区 790 passed / 0 failed。仍未有页面完成
  视觉迁移或偏好/重命名 UI 接线。
- 2026-12-30（第三波完成代码与第一切片）：AppFrame/Chat DSH 视觉首版与全部页面真实第一切片落地；
SQLite 追加 v6–v12；PageHost 16 槽全部接入（Chat 内建）；全 workspace **1177 passed / 0 failed**
（77 suites，18 ignored），UI **379 passed**，fmt、wasm check 与全 workspace clippy 通过。
  每页能力与限制见 §4.1。真实 Chrome/Edge、桌面窗口视觉/交互验收仍未完成，页面不宣称完整 parity。
- 2026-12-30（第四波）：修复 wasm 时钟阻断（`ca7f142`、`f5699d3`），在独立干净 worktree 实测
  Chrome 153/Edge 159 各 16/16 页 + 9/9 动作通过（[基线报告](../reports/dsh-visual-e2e.md)）；
  修复 Market→Skills 缓存刷新；补齐 Agents 同步运行、Profile 改名/改密与 Shell 同步、Notifications
  删除/清空、Plugins 工具启停（schema v13）、Models Provider 管理与运行时默认切换（schema v14）、
  Media 文件选择/上传/预览、Chat 会话管理与助手 Markdown；桌面残留单实例锁自动恢复。全 workspace
  **1249 passed / 0 failed / 17 ignored（81 个测试结果套件）**，UI **410 passed**；fmt、
  全 workspace clippy（`-D warnings`）、rustdoc（`-D warnings`）、client+web wasm 通过。单实例修复
  定向测试 platform 49、desktop 27 通过。第四波最终浏览器 E2E 与真实桌面窗口验收尚未完成。
  旧栈 B2–B6 未删，PRD 与交接稿已重写。
- 2026-12-31（配置统一与生产基础第一波）：完成类型化运行时设置管理 API/CLI `--config`/旧 env 显式化、
  Provider/Agent 去 env 依赖、桌面 config v2/DPAPI 回退/启动日志、客户端 endpoint+transport policy/
  SSE 退避/安全 HTTP 默认值、UI 主题语言持久化与 Memory/Admin 修复；修复第四波 E2E 的两个真实 bug
  （Agents 新建会话刷新 Chat 列表、暗色 Markdown 表格可读性）。全 workspace **1319 passed / 0 failed /
  17 ignored（83 个测试结果套件）**，UI **423 passed**；fmt/clippy/rustdoc/wasm 全通过。第四波 E2E
  （5d8c655）Chrome/Edge 各 16/16 页 + 90/90 技术动作；两处 bug 已于 `0b67c2a` 由 Chrome/Edge 真实复验通过。
  Remote/CUA、安装/增量更新、DPAPI registry 凭据、token 持久化与桌面真机验收仍待做。
- 2026-12-31（E2E 阻断修复与复验）：`bd7c262` 真实复验暴露 SSE jitter seed 使用 `SystemTime` 导致 wasm
  trap（Chat 发送后无 POST turns）；`0b67c2a` 改用浏览器 `Date.now()` + atomic 序号。Chrome 153/Edge 159
  在 `0b67c2a` 各 16/16 页、18/18 技术期望、10/10 功能断言通过，0 console/JS/HTTP/401 错误；Agents 新会话
  刷新与暗色 Markdown 表格可读性均真实复验。证据：[修复复验](../reports/dsh-visual-e2e-fourth-wave-fixes.md)、
  [bd7c262 阻断](../reports/dsh-visual-e2e-fourth-wave-fixes-bd7c262.md)。
- 2026-12-31（Rust server 与发布基础第一切片）：新增 `chiron-server`（22 tests：`/v1/meta`、
  `/v1/client/config`、健康检查、`init-admin` 密码环境变量→Argon2id/审计、无默认管理员/local bootstrap、
  设备桥/CUA 501 占位、共享 gateway API）与 `chiron-update`（18 tests：固定证书指纹的签名清单、
  GitHub stable 检查、下载 SHA-256、离线 apply/回滚）。workspace 版本 `2.270101.1`，新数据根
  `%APPDATA%\Chiron\v2`、不读旧 Electron 数据；自签 RSA-3072 证书公钥/指纹入库、私钥仅仓库外；NSIS/
  草稿 Release workflow（旧 V2 tag 收窄）/34 个新依赖许可与安装包许可校验通过本地 dry-run。合并后全
  workspace **1361 passed / 0 failed / 17 ignored（91 个测试结果套件）**，UI **424 passed**；fmt/clippy/
  rustdoc/client+web wasm 全通过（[发布 P0+P1](../reports/production-release-update-p0-p1.md)、
  [许可证审查](../reports/production-release-licenses.md)）。桌面更新 UI/调用与 delta、设备桥/CUA、
  真实 Release/安装/升级/回滚/Secrets 与真机验收仍待做。
- 2026-12-31（V2.270101.1 发布与安装验证）：本地 release profile 构建成功（`chiron-desktop` 46,436,352 B、`chiron-updater`、`chiron-update-tool`）；按项目自签证书签名桌面/更新器/NSIS 安装包，固定证书验签通过；GitHub `release` Environment 已配置加密 Secrets；tag `V2.270101.1`（源码 `f5a156f`）已推送。
  GitHub Actions 排队约 47 分钟未获 runner，释放 run 已取消；通过本地真实构建产物发布公开 latest Release
  <https://github.com/Athenavi/chiron/releases/tag/V2.270101.1>（安装器 11,634,408 B、payload 16,544,306 B、
  签名清单、SHA256SUMS）。从该 Release 重新下载后三资产哈希匹配、签名清单与安装器/安装后 exe 固定证
  书验签通过；静默安装退出 0，安装版 `--version` 输出 `Chiron 2.270101.1`；旧 Electron 安装与
  `%APPDATA%\Chiron` 旧数据时间戳未变。证据见 [V2.270101.1 验证记录](../reports/release-v2.270101.1-verification.md)。
  **该版本未启用 cloud、设备桥/CUA、应用内更新 UI；仍属 Rust 桌面基线发布，不等于生产功能全部完成**。
