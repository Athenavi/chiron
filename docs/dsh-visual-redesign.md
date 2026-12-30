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
| 3 | AppFrame：移除全局标题栏/状态栏，三栏布局、可折叠 Sidebar、Chat 会话区迁入侧栏、Header/Tab、Home Hero | 拆分 `shell.rs` 为 frame/sidebar/header/page 模块 | 待开始 |
| 4 | Chat：用户右对齐气泡、助手无边框 Markdown/纯文本、DSH 流程行（thinking/工具/历史卡）、审批警告卡、Composer、统计 pill、流式状态 | 新 `chat_view.rs` / `composer.rs`，保留 `chat.rs` 状态机 | 待开始 |
| 5 | 全部页面真实实现并完整接线：Home、Workbench、Knowledge、Memory、Skills、Agents、Plugins、Market、Media、Notifications、Billing、Models、Profile、Settings、Admin 等；逐页盘点所需后端能力与真实动作 | 新页面模块、`chiron-client`/gateway/engine/store 按需 | 审计完成：16 页 0 页完整、1 页主链、2 页部分、13 页占位；偏好/会话重命名公共后端已落地，其余领域与 UI 接线待做 |
| 6 | Web 入口/品牌资源/构建、桌面真实窗口启动修复、Windows 标题栏/托盘/外观与性能 | `chiron-web/**`、`chiron-desktop/**`、`chiron-platform/**` | 桌面 Tokio 启动修复已完成；Web 入口/窗口外观/性能待开始 |
| 7 | 回归与验收：单测/组件测试/wasm/桌面真实启动/Chrome+Edge E2E、截图对照、差异清单、文档与提交 | 全部 | 待开始 |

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

### 第三波及后续

1. **UI 壳层与 Chat（最高优先）**：由 Shell owner 先将 `shell.rs` 拆出 frame/sidebar/header/page 与
   chat/composer 模块，再迁移 AppFrame、Sidebar、Header、Hero 与 Chat（用户气泡、无边框助手正文、
   DisclosureRow 工具/思考/历史卡、审批警告卡、Composer、Token pill）；保留现有 ChatState/SSE/审批
   语义，给页面 agent 留出 `pages/*` 文件槽。
2. **页面真实实现与接线**：按审计 §7 的 G1–G7 分组推进（身份/偏好/通知、Models/Usage/Home、Workbench、
   Knowledge+Memory、Skills+Agents、Market+Media、Admin）；共享 API 注册/迁移只由 API owner 修改，
   每页必须先有真实 client 调用与可用动作，再接 UI。旧 `/v1/conversations`、`/submit` 不得恢复为第二套链路。
3. **双端接入与收口**：登录/登出/偏好 UI、Web 入口与静态资源、真实桌面窗口视觉/键盘验收、Chrome/Edge
   截图与 E2E、历史工具卡/审批/停止回归；最后清理旧 Chiron 视觉常量与冗余占位代码。

每波都遵守文件所有权，完成后由 root 集成、跑全量验证并提交；不得以 FakeClient 单测、空表/假 Toast、
静态页截图或占位页冒充实装完成。

## 4. 当前已知阻塞/缺口

- **桌面真实启动**：原首次 hydration 的 `no reactor running` panic 已在第一波修复并有真实启动日志
  证明（见上）；仍需在后续波次完成真实窗口视觉/点击/IME 验收（本次 CUA 授权超时，未取得截图）。
- **全部页面真实接线**：审计已完成（见上）；当前仅 Chat 有真实主链，Home/Settings 部分真实，
  Workbench + 12 页为空占位。偏好/会话重命名的后端已落地但 UI 尚未接入；登录 UI、偏好/会话管理 UI、
  模型管理、上传、通知生产者与其余领域后端仍是缺口；必须按真实接口逐页补齐，不能用 FakeClient 单测、
  空表、假 Toast 或占位页冒充完成。
- **状态与数据的刷新恢复**：Token 用量不持久化、待审批中刷新/重启恢复未实现、历史工具卡只读；
  这些在 Chat 重做时按产品优先级处理，不因视觉重构而回退，也不谎称已支持。
- **测试环境**：全量构建在高内存压力下曾出现缓存/分配异常，并行编译需限制 job 数并避免多个 cargo 同时
  写入同一 target；`chiron-ui --target wasm32 --all-targets` 的既有测试 `FakeClient` async_trait 问题
  仍需在组件/测试迁移中一并收尾。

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
