# main → gpui-kit 深度功能差距、并行工作包与切主门禁（2026-12-31）

> **Wave 2 时效更新（2026-12-31 晚，本报告审计之后）**：本报告基于 `6ea7b6e` 的 HEAD 审计，**“尚未追平”的结论不变**；其后 `6694c8e` 与当前工作树已落地媒体库完整管理、Memory 自动化后端、Admin 系统状态/诊断/监控/服务只读接口、Settings `local_bootstrap` 开关、知识库摄取/分块/检索、MCP 配置客户端/UI、Git 写工具、审批恢复持久化、设备桥状态页、CUA 驱动/同意、2FA/API Key UI、Welcome/StartupCenter/404/SchemaMismatch 等。最新机器校验：`python scripts/check_parity.py` → OK；**19 done / 146 partial / 534 pending / 0 retired，open 680**；`--fail-on-open` 仍 exit 7。增量证据见 `reports/main-parity-ledger-2026-12-31.md` §5.5 与 `contracts/parity/*.json`。下文“未实现/无 UI/无测试”等表述以 6ea7b6e 为时点，不代表 Wave 2 现状。

> 审计方式：只读代码与 git 对象；**未实现功能、未修改代码/现有文档、未运行测试**。唯一写入文件是本报告。
> 审计对象：`main` = `614145f8a2`（2026-12-29，旧 Electron/Vue/Go/Python 栈完整保留）；`gpui-kit` = `6ea7b6e7eb`（2026-12-31，工作树 HEAD）。
> 计数口径：旧 HTTP 路由取当前 `contracts/http-routes.json`（仍由 main 的 Go 路由提取，522 条、515 个唯一 method+path）；旧 IPC 取 `contracts/desktop-ipc.json`（65 个 channel）；旧静态工具取 `main:python-engine/app/tools/groups.py` 的 18 个组、74 个工具名；Rust 路由取 HEAD 源文件的 `.route(` 声明及其中注册的 HTTP method。

## 0. 先校正两个会影响决策的事实

### 0.1 分支方向与任务描述相反

在 HEAD 上实测：

- `git merge-base --is-ancestor main HEAD` 返回 0；`main` 是 HEAD 的祖先。
- `git rev-list --left-right --count main...HEAD` 输出 `0 54`：**main 独有 0 个提交，HEAD 独有 54 个提交**。相对 main 是 ahead 54 / behind 0，不是“0 ahead / 53 behind”。
- `git status` 当时显示 `gpui-kit` 相对 `origin/gpui-kit` ahead 4；这不影响上述祖先关系。

因此：**旧栈全部代码仍在 gpui-kit 树内，不存在“要先把 main 的 53 个提交合并进来”的代码债**。真正缺的是产品能力，不是提交历史。把 main 指针移到 gpui-kit 是一次快进，不会自动删除旧 Electron/Vue/Go/Python 栈，也不会自动让旧用户切换到 Rust。切主必须分别回答“指针切换”与“产品追平/退场”，见 §6。

### 0.2 审计过程中工作树被并行任务改动

开始时工作树干净；审计中发现未提交改动持续出现并变化，涉及 workspace search/git、device client、MCP、settings 等文件（如 `chiron-engine/src/workspace.rs`、`chiron-gateway/src/{router.rs,workspace.rs}`、`chiron-client/src/{client.rs,http.rs,protocol.rs,devices.rs}` 等）。**本报告的每个数字都取 `git show HEAD:<path>` 或 `git grep HEAD`，未把工作树改动计为完成。** 这些在途改动说明并行 agent 已在进行部分工作包；实现时须按文件租约收口，不能让第二个 writer 重写同一文件（§5.1）。

## 1. 结论摘要

1. **尚未追平 main，更未超越。** HEAD 的 58 条路由声明/86 个 method+path，对应旧栈 522 条/515 个唯一 method+path；页面为 16 个模块（15 个导航页 + Login，另有内建 Chat，共 16 个导航入口），旧栈有 25 个顶层 Vue view、13 个命名 Admin 子路由；Agent 侧只有 **5 个真实工作区工具**，旧栈有 **18 组、74 个静态工具**，此外还有动态 MCP/插件/CUA 工具。
2. **最近提交确实增加了可用的垂直切片，不能抹掉：** 远程启动与 DPAPI token、连接设置 UI、设备桥 v2 控制面、MCP stdio 客户端、Workspace 文本编辑/保存、运行时设置 Admin UI、托盘/原生通知基础模块均有真实代码和测试。但这些多数尚不是完整产品面。
3. **最大的“伪完成”风险在“底层已有模块，但没有用户路径”：**
   - MCP stdio 客户端 2398 行、16 个测试，HEAD 中没有 engine 之外的引用；没有配置 UI、没有 ToolRegistry 接线、没有 `use_capability`、没有 cua-driver。
   - `chiron-platform` 的 tray/notify 模块已有真实实现和测试，HEAD 中 `chiron-desktop`/`chiron-ui` **零引用**，用户看不到托盘或系统通知。
   - `chiron-update` 已有 updater 二进制、服务、delta；HEAD 中桌面只引用了版本常量，没有启动检查、更新 UI、下载/安装/回滚调用。
   - 设备桥的 server 路由/WS/设备表/撤销是真实控制面，但 `/v1/meta` 明确 `cua_remote=false`，`client/config` 的 CUA 列表为空；**没有 fs.* 或 cua.* 操作，也没有桌面设备客户端**。
4. **P0 不是“再补几个页面”，而是一个能力栈：** Agent 循环/工具/审批/运行时可靠性与模型绑定 → MCP/CUA 能力宿主 → 设备桥数据面 → Chat/Workbench 日常闭环 → 桌面生产壳与账户安全。page parity 里的许多页面依赖这些底座。
5. **优先顺序建议：** 先把 §5 的 P0-1～P0-5 作为五条并行主线（各线内部再按文件拆分）；P0 全部通过后再扩 P1 页面，避免“页面齐全但不可用”。

> 文档时效提醒：`production-remote-cua-design.md` 头部仍写“设计报告，尚未实施”（旧基线 `1068f37`）。相对该基线，HEAD 已落地：配置 v2 与 remote 启动/token 持久化的一部分、`/v1/meta` 与 `/v1/client/config`、设备证明/票证/WS 控制面以及 MCP stdio 客户端。**它没有落地的是 S3 文件操作、S4 CUA host、S5 远程 CUA、S6 写回/策略、S0 全部配置细节和文档中大量验收项**；因此不能把“部分实施”读成 S0–S7 完成，也不能把设计中的安全目标当成已经实现的证据。

## 2. 规模基线对照

| 维度 | main（旧栈） | HEAD（Rust） | 说明 |
| --- | ---: | ---: | --- |
| HTTP 契约条目 | 522（515 唯一 method+path） | 52 gateway `.route` 声明 / 80 method+path；server 另 6/6；合计 58 / 86 | 旧契约含内部路由；Rust 路径形状不同，不能按条数 1:1，但量级差距约 6 倍 |
| Desktop IPC | 65 channel（37 个 `invoke`） | 无 IPC 层；原生调用 | 65 个 capability 尚未有逐项“等价/替换/退役”映射 |
| Frontend API 路径契约 | 197 | — | 旧 Vue composables/api 的覆盖上限 |
| 顶层 Vue view | 25 个 `views/*.vue`；`views/**/*.vue` 共 55 | 16 个页面模块；16 个导航入口（含 Chat） | 旧：Home/Chat/Models/Agents/Skills/Billing/Profile/Media/Plugins/Knowledge/Market/Memory/Notifications/Admin 等 + Welcome/StartupCenter/Invite/ChangePassword/API Keys/Prices/Share/Schema 等 |
| Admin | 177 条路由；13 个命名子路由 + Layout | 3 个 Admin 分区（Users/Audit/Settings）；5 个 admin method+path | Users/Audit 已做；Settings 仅 10 个运行时键；Providers 移到 Models；其余 9 个 Admin 分区无等价页 |
| Agent 静态工具 | 18 组、74 个名称；动态 MCP/插件/CUA 另计 | 5 个工作区工具（list_files/read_file/search_files/write_file/edit_file） | 只有 fs_read/fs_write 两组有近似实现，其余 16 组无 Agent 可调用工具 |
| Agent 循环 | Python 多工具、子代理、后台作业、压缩、审批、隔离 | 顺序执行 tool calls；单工具审批、取消、max_steps | 无并行工具、持久化待审批、上下文预算/压缩、重试/断点恢复；profile 的 model/tools 未生效 |
| 数据库 | 旧 Alembic/PG（本地还有旧数据栈） | SQLite schema v15 | v15 新增 devices / device_proof_nonces；无 PostgreSQL 后端 |
| 测试资产 | 307 个 Go `_test.go`、457 个 Python 测试文件、241 个 Vue spec、64 个 Electron test 文件 | HEAD 源码 1506 个 `#[test]`/`#[tokio::test]`/`#[gpui_kit::test]` 属性 | Rust 数字是**源码属性计数，不是本次执行结果**；最近一次文档化的全量运行是较早提交 1361 passed，最新 6ea7b6e 没有新的全量报告 |

计数器纠偏：旧 `tools/groups.py` 的 63 个字面工具名之前易被误读为总数；该文件另以 `_BROWSER_TOOLS` 常量为 browser 组提供 11 个名称，**准确静态总数是 74**。`main` 的旧 `main-parity-gap-analysis.md` 所写“52 条 route 声明、3 个工具”是更早 HEAD 的事实，已被本报告替换。

### 2.1 服务端自报能力（HEAD 的硬证据）

`chiron-server/src/http.rs` 的 `FeatureFlags` 明确声明：

- `auth_password/sessions/messages/events_sse/client_config = true`；`turns/approvals` 取决于是否解析到可用 Provider（否则 503）。
- `device_bridge_v2=true`、`device_management=true`；但 `cua_remote=false`、`tools=false`、`workspace_api=false`。
- `postgres=false`、`multi_tenant=false`、`team=false`、`web_ui=false`、`api_key_login=false`、`local_owner_bootstrap=false`。

这张表应被视为**当前能力事实源**。任何路线图/宣传不得把 `device_bridge_v2=true` 读成“远程桌面控制已可用”；它只代表身份/票据/WS 生命周期可运行。

## 3. P0/P1/P2：真正的缺口与优先级

### 3.1 P0：不补齐就不能称为 main 的可用替代

| 编号 | 缺口 | 当前事实（HEAD） | 为什么 P0 |
| --- | --- | --- | --- |
| **P0-1** | **Agent 运行时与工具体系** | 5 个静态工作区工具 vs 74 个旧静态工具；顺序执行；没有 shell/PTY、git、web、后台 jobs、subagent、browser、media、kb/memory 工具；无上下文压缩/预算、并行只读工具、审批恢复；profile 的 model/tools 只存储不生效（UI 已诚实标注） | 这是 Chat、自动化、CUA、Workbench 的共同发动机。只有 5 个文件工具时，Rust 版无法承担 main 的 Agent 工作 |
| **P0-2** | **MCP 与本地 CUA 宿主** | MCP stdio 客户端完整但零接线；无 MCP HTTP/OAuth；无 cua-driver 二进制/版本哈希/`telemetry disable`；无 MCP→ToolRegistry、`use_capability`、工具审批、CUA host、ConsentGate；Plugins UI 明确说 MCP/安装/OAuth 未实现 | 用户明确要求远程 CUA 是产品功能；MCP/CUA 也是 main 插件面/工具面的核心。没有 P0-2 就无法进入 P0-3 |
| **P0-3** | **设备桥数据面与远程 CUA** | server 只有控制面；没有 `fs.*`/`cua.*` 操作、没有 root/project 授权、没有桌面设备客户端、没有 DPAPI 设备私钥、没有远程 CUA 路由；tickets/hub 仅进程内单实例 | 没有它，远程桌面只是“连上了一个聊天空壳”。设备桥必须真实执行远端设备文件/桌面动作，且安全语义可验证 |
| **P0-4** | **Chat 与 Workbench 日常闭环** | Chat 有 SSE/tool/approval/cancel/history 与重命名/删除；缺附件、待审批跨刷新/重启、并行工具、上下文控制、断流恢复等。Workbench 有真实文件树/浏览/文本编辑保存；HEAD **无**搜索/Git/终端/检查点，工作区为部署级共享根，不是用户项目；56 条旧 SessionMap 路由完全无对应 | main 的日常高频面是 Chat + Workbench；缺附件/恢复和 Git/终端会直接迫使用户回到旧栈。SessionMap 是 P1，但 Workbench 基础是 P0 |
| **P0-5A** | **桌面生产壳与更新** | 65 IPC 中 BrowserView 16、安全 10、设备/配置 8、项目/文件 6、桌面壳 4、更新 3；HEAD 无托盘/原生通知接线、无更新 UI/启动检查/回滚调用、无 Quick Ask/全局快捷键、无 BrowserView、无项目根授权/文件选择；通知只在应用内 DB；`chiron-update` 的库/CLI/增量已存在 | 替代 Electron 桌面不等于有一个能自动更新、可通知、可托管的 exe。缺少这些用户会感知“退步”，且无法安全发布到旧用户 |
| **P0-5B** | **账户安全与 2FA** | 有 Argon2id、session token、DPAPI 远程 token、profile 改名/改密、remote 隐藏 local owner、server 强制禁 local bootstrap；**无 TOTP/2FA、恢复码、Windows Hello、API key 登录/管理、会话设备管理、token 轮换、跨进程登录限流**；本地模式即使设置口令后 local owner bootstrap 仍可用，桌面 UI 不暴露关闭入口 | 2FA/API key 是 main 的真实安全能力；local owner 免密路径会成为新增 2FA 的旁路。不能只做“表面 2FA”而不处理本地/远程分支、凭据存储与审计 |

### 3.2 P1：主要产品面/工作流，未达到 P0 但完整追平前必须做

| 缺口 | 当前事实与数量 | 影响 |
| --- | --- | --- |
| **知识库摄取与检索** | 20 条旧 kb 路由；HEAD 只有 KB/文档 CRUD、UTF-8 文本、关键词检索；无上传/PDF/Office 解析、分块、索引任务、embedding/向量/语义检索、引用、权限/分享 | main 的知识库是核心差异化能力；目前只是“手动文本表格” |
| **Memory 自动体系** | 13 条旧 memory 路由；HEAD 6 个 CRUD/关键词/purge method+path；无自动抽取、摘要、embedding/向量、冲突合并、保留策略、导入导出 | Agent 无法形成跨会话长期记忆 |
| **Media 完整管理** | 15 条旧 media 路由（含 `/media/s/`）；HEAD 5 个列表/上传/详情/删除/内容端点，≤512 KiB，5 种格式；无文件夹/标签/移动/复制/冲突/属性/缩略图/另存/签名 URL/分享/分块 | 用户媒体库只能做演示级文件存取 |
| **Market/Plugins/Agents/Skills 生态深度** | Market 仅本地 JSON 索引 + 纯 Skill 安装（2 条 market 路由）；Plugins 仅运行时工具清单 + 工具启停（2 条路由）；Agents 仅 CRUD + 同步 one-shot（6 条路由）；Skills 仅 CRUD/启停/System 指令注入（5 条路由） | 无远程源、安装/升级/卸载/签名信任，无插件/MCP/OAuth，无 Agent 异步/历史/共享，无技能动态工具/沙箱 |
| **Admin/Billing** | Admin 177 条旧路由，HEAD 5 个 method+path；Billing 6 条旧路由，HEAD 只有 1 个 usage 聚合；缺价格/成本/预算/付款/发票/导出；缺 Monitor/Diagnostics/Service/DataStores/Shares/Personas/KnowledgeConfig/MarketSources/Deps | 团队运维和成本管理无法替代 main；单机也有“看不到状态/无法排障”的问题 |
| **缺失页面与流程** | 未找到独立页面/流程：Welcome/Onboarding、StartupCenter、InviteAccept、ChangePassword 独立页（Profile 内有改密）、UserApiKeys、Billing/Prices、SessionMap、Share/short share、SchemaMismatch、404；13 个旧 Admin 命名路由中 9 个无对应 | 打开旧链接/首次使用/排障/分享/邀请会直接掉到无页面；这是“产品可见”的 parity 缺口 |
| **原生桌面体验** | `chiron-platform` 有 tray/notify 基础但未接 desktop；无 BrowserView 16 IPC、Quick Ask、全局快捷键、语音、项目根授权/文件选择、本地栈管理、清数据；原生通知只剩 DB 应用内通知 | 用户会把“能打开窗口”与“完整桌面产品”区分开；这决定卸载 Electron 后是否“退步” |
| **Agent/Chat 高级质量** | 无 Chat 附件、待审批持久恢复、并行工具、工具重试策略、上下文预算 UI；无 BrowserView/浏览器工具的像素/网络策略；无 token 用量完整展示链（只在部分路径/文档有争议） | 长任务/复杂任务的可靠性与可诊断性不足；不能只做单轮聊天演示 |

### 3.3 P2：团队、多端与旧栈退场，不能永久跳过

| 缺口 | 当前事实 | 影响 |
| --- | --- | --- |
| **团队服务端** | server 只有 SQLite；`postgres=false`、`multi_tenant=false`、`team=false`；没有真实 PG、邀请/完整 RBAC/配额/审计闭环、跨实例登录限流 | main 的团队 Web 与多租户部署无法替换；如直接切流会丢失团队用户 |
| **团队 Web** | `web_ui=false`；`chiron-web` 可构建/wasm smoke，但 standalone server 不托管完整团队 Web；旧 Vue 仍服务团队 | 只能替换桌面，不能替换团队入口 |
| **多端/多副本设备** | 设备票/连接在进程内，文档明确单实例；无 Redis/DB 协调、无多副本 hub、无设备项目能力路由 | 团队生产部署不能水平扩展；撤销/在线状态只在单副本正确 |
| **IM/超级代理/子代理** | 旧 im 15、superagent 10、subagent 7 路由，Rust 无对应 | 团队自动化/机器人能力清零；属于 main 完整产品缺口 |
| **跨平台/语音/ACP** | Windows 优先；audio/voice、chiron-acp、macOS/Linux 未建；`chiron-acp` 规划中未建 | 影响非 Windows 与 CLI/IDE 生态，不是单机首发阻塞，但不能称完整替代 |
| **旧栈退场** | B2–B6 全未满足；旧栈仍随 main 的 HEAD 存在（也是回滚网） | 旧栈不删除就不能宣称“全栈 Rust”；但删除必须以逐模块 parity + 真实灰度证据为前提 |

## 4. 四类状态：到底哪些是真的，哪些是“半成品”

### 4.1 已真实接线并可用（可保留、不要回退）

- **认证/会话**：密码登录、local owner bootstrap（loopback）、session 校验/登出、profile 改名、改密（Argon2id，保留当前 token、吊销其余 token）、remote 隐藏 local owner；Argon2id 与 bcrypt 兼容路径；跨用户/租户 404。
- **Chat 主链**：会话创建/重命名/删除、消息拉取、回合创建、SSE text/thinking、工具卡与历史回放、审批 approve/reject/edit、取消、回复重试；消息工具字段白名单。
- **模型管理**：部署级多 Provider CRUD/启停/设默认/探活，Chat/Agent 回合按默认 Provider 解析；密钥仅环境变量名引用（不是明文）。
- **Settings/Admin**：用户偏好主题/语言；Admin Users 搜索/分页/角色修改 + 审计；Audit 分页；10 个 typed runtime settings 的 CAS/RBAC/审计/重启标记；Admin Settings 页面真实接线。
- **个人数据 CRUD**：Memory 手动 CRUD/关键词/purge；Skills CRUD/启停/System 注入；Agents CRUD/启停/Instructions 注入/同步 one-shot；Notifications DB 分页/已读/删除/清空；Media 上传/查看/删除；KB/文档 CRUD + 关键词检索；Market 本地索引 + 纯 Skill 安装；Plugins 工具偏好。
- **Workspace**：鉴权后的文件树、UTF-8 文本读取、`write_file`/`edit_file` 审批门；Workbench UI 的文件浏览/预览/<256 KiB 文本编辑保存；路径守卫与原子写；对应测试。
- **Remote 启动**：配置 v2 的 local/remote 分支；remote 不启动内嵌 SQLite/gateway/agent/provider；`/v1/meta` 探测与兼容拒绝；DPAPI token 持久化；连接设置写入 config 并提示重启；`remote` 无法通过 local owner 登录。
- **设备桥控制面（server-only）**：Ed25519 证明、TOFU 绑定、一次性票据（只存 hash、60s 内、绑定 audience/tenant/user/device/project/token digest）、`chiron-device.v2` WS hello/ready/heartbeat、单连接替换、撤销；SQLite v15 devices/nonces；6 个 server 路由。
- **平台基础**：单实例锁、DPAPI secret store、路径守卫、URL 策略；tray/notify 模块（尚未接 desktop）。
- **发布基础**：签名清单、固定证书指纹、GitHub stable 源、SHA-256 下载校验、离线 apply/rollback、NSIS、`chrdelta-v1`；CLI updater 工具；本地发布/安装验证记录。

### 4.2 已实现但未接线（模块/库在产品路径上不可达）

| 能力 | 已有代码/测试证据 | 未接线的位置 |
| --- | --- | --- |
| MCP stdio 客户端 | `chiron-engine/src/mcp.rs`（2398 行）、`tests/mcp.rs`（16 tests）、`bin/mcp_test_server.rs`：握手/分页/单帧 8 MiB/取消/进程回收/最小环境 | HEAD 除 engine 外无 `McpClient` 引用；未接 ToolRegistry、网关、UI、配置、审批、cua-driver |
| 托盘/原生通知 | `chiron-platform/src/tray.rs`、`notify.rs`；HEAD 中 desktop/UI 无 `TrayService`/`NativeNotifier` 引用 | 无 desktop 生命周期、候选回调、unread badge 数据源、通知点击路由、权限/关闭策略 |
| 自动更新 | `chiron-update` 的 service/apply/client/delta/archive 与 `chiron-update-tool`/`chiron-updater` 二进制、测试 | desktop `main.rs` 无更新检查/确认/下载/进度/安装/回滚调用；UI 无 About/更新卡；真实签名发布链尚未接入桌面 |
| 运行时设置 CLI / 远程连接 | CLI `settings` 命令；desktop 远程启动；UI 连接设置 | CLI settings 未在桌面 UI 暴露所有启动检查；远程连接 UI 已接，但没有设备桥状态/设备管理入口，也没有多连接配置 profile |
| 设备管理 HTTP 与客户端 DTO（在途，非 HEAD） | `chiron-client` 工作树新增 `devices.rs`，HEAD 没有该文件；server 已有 GET/DELETE devices | 不能计为 HEAD 完成；需合入后才有“设备列表/撤销”的用户路径与桌面 UI |
| Workspace 搜索/Git（在途，非 HEAD） | 工作树 `workspace.rs`/router 新增 search 和 git 路由，HEAD 没有 | 报告按 HEAD 视为缺失；合入前不能给“搜索/Git 已追平”的验收 |

### 4.3 只有后端 / 只有 UI / 占位（最危险的一类）

- **设备桥数据面**：只有 server 控制面；没有 `fs.*`/`cua.*` 请求、root 授权、项目映射、桌面客户端、DPAPI 设备私钥；`cua_remote=false`，WS `capabilities=[]`。不能把 `/v1/devices`、ticket、WS 当作远程 CUA。
- **CUA**：HEAD 没有 cua-driver 资源/版本清单/哈希、没有 CUA host/ConsentGate、没有 bundled binary；Plugins UI 的“工具启停”不是 MCP/OAuth/外部插件管理。
- **Profile 的 2FA/Hello/API Keys**：只有三语标签和“未实现”说明，不提供假按钮；后端没有接口、表或状态机。
- **Agents 的 model/tools**：保存并返回字段，但运行时仍使用当前 Provider/工具集；UI 明确标注“仅保存”。这不是已经生效的配置。
- **SSE/审批恢复**：已有运行期 SSE/审批/取消/历史卡；但**待审批票据不持久化，无 pending approval GET，刷新/重启不恢复**；不要被“历史工具卡”测试迷惑。
- **Server `/v1/meta`/`client/config`**：真实自查能力（优点），但 flags 明确 `tools=false`、`cua_remote=false`、`team=false`；当前客户端只把 meta 用于 remote 启动探测，不等于远程能力已开放。
- **Chat Markdown/usage/重启**：实际页面有 Markdown 基础；部分高级项（附件/用量/恢复）仍缺，不能写“Chat parity”。

### 4.4 完全缺失（HEAD 无产品实现）

- 页面：Welcome/Onboarding、StartupCenter、InviteAccept、独立的 ChangePassword 流程、UserApiKeys、Billing/Prices、SessionMap（56 路由无对应）、公开 Share/短链、SchemaMismatch、404 页面；Admin 的 9 个缺失分区（见 §4.5）。
- Agent 工具/runner：shell/PTY、web、git、后台 jobs、subagent、browser 11 工具、media/voice、kb/memory/skill 工具、todo/ask_user/tool_search；上下文压缩；无 jobs/traces API。
- 桌面：BrowserView 16 IPC、Quick Ask、全局快捷键、系统托盘/通知接线、应用内更新、项目根授权、文件选择/打开路径、本地栈启动中心/修复/清数据、语音。
- 安全：TOTP/2FA、恢复码、Windows Hello、API key 登录/管理、设备/会话撤销列表（面向用户）、token 轮换、跨实例登录限流、KMS 信封加密。
- 团队：PostgreSQL、真实多租户/RBAC/邀请/配额、团队 Web 托管、IM/superagent、多副本设备桥、ACP、macOS/Linux。
- 数据：桌面旧库不导入是已确认 D-3 决策，不列为缺陷；但若团队端继续承接旧 PG 用户，团队迁移/回滚尚未做，必须单列门禁。

## 5. 分域深挖

### 5.1 页面

HEAD 的 16 个页面模块 = 15 个导航页（Home、Workbench、Knowledge、Memory、Skills、Agents、Plugins、Market、Media、Models、Notifications、Billing、Profile、Settings、Admin）+ Login；Chat 为内建页面，合起来 16 个导航入口。旧栈 25 个顶层 view 不是 25 个导航页，但覆盖了当前缺失的公共/异常/首次使用流程。

| 页面 | HEAD 真实能力 | 还缺什么（以 HEAD 为准） | 判断 |
| --- | --- | --- | --- |
| Chat | 会话/消息/SSE/工具/审批/取消/历史回放/重命名/删除/回复重试/Markdown | 附件、待审批恢复、并行工具/上下文、断流恢复，较长任务的持久化与恢复 | 主链可用，P0 深化 |
| Home | 用户、最近会话、创建会话、usage 摘要 | 工作台式首页、更多洞察 | 第一切片 |
| Workbench | 真实目录树、UTF-8 预览、<256 KiB 文本编辑保存、错误/重试/防重 | 搜索、Git、终端、检查点/还原、冲突、协作/历史、文件新建/删除/重命名；部署共享根而非用户项目 | **部分**；HEAD 不是完整 Workbench |
| Knowledge | KB/文档 CRUD、关键词检索、文本查看/编辑 | 上传/解析/分块/索引/向量/引用/权限/分享、Markdown 渲染 | 手动文本库 |
| Memory | 手动 CRUD、作用域/类型/标签、关键词、purge | 自动抽取/摘要、向量、冲突合并、保留、导出/共享 | 手动记忆库 |
| Skills | CRUD、搜索/启停、启用技能临时注入 System | 动态工具/沙箱、安装/发现/升级、MCP 技能 | 第一切片 |
| Agents | CRUD、启停、Instructions 注入、同步 one-shot、新建会话关联 | 异步/取消、历史、model/tools 生效、共享/复制/导入导出 | 第一切片 |
| Plugins | 运行时清单/安全摘要、按用户工具启停（v13） | MCP、安装/卸载、OAuth/allowlist、动态注册 | UI 明示未做 |
| Market | 本地 JSON 索引、搜索/分页、纯 Skill 安装、来源 manual | 远程源、Plugin/Agent/代码安装、升级/卸载、签名信任 | 本地演示级 |
| Media | 列表/上传/详情/删除/内容，类型嗅探、512 KiB、桌面文件选择器/Web input、预览 | 文件夹/标签/移动/复制/分享/签名 URL/缩略图/分块 | 基础可用 |
| Notifications | DB 分页、未读、已读/删除/清空、真实系统事件 | 原生通知、托盘角标、点击会话、推送 | 应用内可用，缺口在桌面 |
| Billing | usage 聚合、范围/状态/模型/UTC 桶 | 价格/成本/预算/付款/发票/导出 | 只读 usage |
| Models | Provider CRUD/探活/启停/默认，回合按默认 Provider 解析 | 凭据加密与 key ring、会话/Agent 级模型、动态模型发现、Provider 审计/平台 owner 门禁 | 管理可用，凭据仅 env 名 |
| Profile | 身份/偏好/logout、改名、改密 | 2FA/Hello/API keys/邮箱/设备列表/独立改密流程 | 缺账户安全 |
| Settings | 服务端偏好、连接设置（local/remote、URL、明文警告、保存后重启）、账户摘要 | 2FA、快捷键、Provider/API 地址/诊断等真实后端项 | 已有真实连接管理；其余未做 |
| Admin | Users 搜索/分页/角色+审计；Audit；10 个 runtime settings 的类型化编辑/CAS/审计 | 其余 9 个旧分区；完整 RBAC/邀请/配额/备份/服务管理 | 3/13 命名 Admin 路由覆盖，Providers 转由 Models 承担 |
| Login | 密码登录、session 检查、local bootstrap、错误分类、remote 隐藏 local owner、server meta 展示 | 2FA/恢复码、忘记密码、邀请、API key 登录 | 主登录可用，安全面不全 |

**当前缺失的页面/路由（旧 Vue 侧证据）**：Welcome/Onboarding、StartupCenter、InviteAccept、独立 ChangePassword、UserApiKeys、Billing/Prices、SessionMap、Share（`/share/:id` 与 `/s/:token`）、SchemaMismatch、404；`views/admin` 的 Monitor/Personas/Shares/DataStores/Diagnostics/Service/KnowledgeConfig/MarketSources/Deps 无 Rust 对应页；Providers 以 Models 形式存在但不是 Admin 子页。旧 `views` 有 55 个 `.vue` 文件，其中 25 个顶层、17 个 admin 目录文件（13 个命名路由 + Layout/面板等）。

### 5.2 HTTP API

当前 API 不是旧路径的复制；判断标准应是“每个用户功能有等价且真实的接口”，同时保留一份显式的旧契约 disposition。下表按旧契约组列主要数量（非全部尾部小组合计）：

| 旧契约组 | 条数 | HEAD 现状 | 结论 |
| --- | ---: | --- | --- |
| `/v1/admin` | 177 | Users/Audit/runtime settings 共 5 个 method+path；其余管理分区缺 | P1/P2；桌面单机仅需必要子集，团队需完整 |
| `/v1/session-map` | 56 | 0 条；无页面/数据模型 | P1 |
| `/v1/internal` | 25 | 0；旧 Go↔Python/桌面内部接口 | P2；按能力映射，不做兼容壳 |
| `/v1/conversations` | 24 | 旧路径未实现；Rust 以 sessions/messages/turns 替代，覆盖基础对话，缺高级形态/批量/分支 | P0 核心 Chat 需补语义，非照搬路径 |
| `/v1/kb` | 20 | KB 集合 2 + KB 条目 3 + 文档集合 2 + 文档条目 3 + 搜索 1，共 11 个 method+path；仅关键词 | P1；需摄取/索引/向量/引用 |
| `/v1/media`（含 `/media/s/`） | 15 | 5 个 method+path；无文件夹/签名/分享等 | P1 |
| `/v1/im` | 15 | 0 | P2 |
| `/v1/agent` | 13 | 旧形状未实现；Rust 的 turns/approval/cancel 覆盖基础；无 63 个工具链 | P0 但按新 API 语义补齐 |
| `/v1/plugins` | 13 | 2（清单 + 工具启停） | P0-2 需补 MCP/安装/OAuth/allowlist |
| `/v1/memory` | 13 | 6（CRUD + 关键词 + purge） | P1 |
| `/v1/system` | 12 | health/meta/client-config + usage 局部；系统信息/诊断缺 | P1 |
| `/v1/skills` | 11 | 5（CRUD） | P1 |
| `/v1/agents` | 10 | 6（CRUD + one-shot run） | P1 |
| `/v1/auth` | 10 | 5（session/profile/password） + local bootstrap；2FA/恢复没有路由 | P0-5B |
| `/v1/market` | 10 | 2（本地 catalog + install） | P1 |
| `/v1/superagent` | 10 | 0 | P2 |
| `/v1/sessions` | 7 | 5；CRUD/重命名/删除已接 | P0 细化 |
| `/v1/subagent` | 7 | 0 | P1（依赖 Agent 工具） |
| `/v1/billing` | 6 | 1（usage） | P1 |
| `/v1/git` | 6 | 0（HEAD；工作树在途不算） | P0 Workbench |
| `/v1/checkpoints` | 5 | 0 | P0 Workbench/安全 |
| `/v1/notifications` | 5 | 6（列表/已读/删除/清空）；原生推送缺 | P0-5A（原生）/P1 |
| `/v1/chat`、`/v1/uploads` | 4+4 | 旧 chat 路径无；无通用上传/分块/恢复 | P0/P1 |
| `/v1/api-keys`、`/v1/jobs`、`/v1/traces` | 3+3+3 | 均 0 | P1（API key 可并入 P0-5B） |
| `/v1/audio`、voice、capabilities、onboarding 等 | 各 1–2 | 除 health/events 外多为 0 | P1/P2 |

**数量级结论**：HEAD 的 86 个 method+path 覆盖了 auth/session/model/CRUD 等“地基”，但旧产品有 522 条（含内部/团队）；在 P0 高价值区，缺的不是几个 endpoint，而是 Agent 工具/运行时、设备数据面、Workbench、账户安全等完整子系统。**不要按 522 条逐条实现**；应建立旧路由→Rust 能力→测试的 disposition 表（§5.1）。

### 5.3 Agent 工具与运行时

旧栈的 18 组/74 个静态工具（不含动态 MCP/插件/CUA）与 HEAD 的 5 个工具对比：

| 旧工具组 | 工具数 | 旧例 | HEAD 等价/状态 |
| --- | ---: | --- | --- |
| memory | 4 | recall/remember/forget/memory_search | 无 Agent 工具；只有 REST 手动 CRUD |
| skills | 5 | skill_list/run/install/generate/discover | 无动态工具；只注入 System 文本 |
| web | 2 | web_search/web_fetch | 无 |
| fs_read | 8 | ls/read_file/grep_files/glob_files/read_image/outline_file/read_archive | 部分：list_files/read_file/search_files；无 glob/grep/outline/图片/归档 |
| fs_write | 4 | write_file/edit_file/replace_in_files/delete_file | 部分：write_file/edit_file（审批）；无批量替换/删除 |
| shell | 3 | shell_exec/execute_python/persistent_shell | 无 PTY/进程执行 |
| jobs | 4 | run_in_background/job_output/job_kill/job_list | 无 |
| code_exec | 1 | run_code（沙箱） | 无 |
| git | 5 | status/diff/log/commit/branch | 无（HEAD） |
| delegation | 5 | subagent/list/read/rerun/resume | 无 |
| browser | 11 | navigate/click/type/read/screenshot/scroll/state/5 tab 操作 | 无 BrowserView/浏览器工具 |
| media | 7 | media_create/image_generate/vision_analyze/video_analyze/STT/TTS/file_analyzer | 无 |
| kb | 2 | kb_list/kb_search | 无 Agent 工具；只有 REST |
| pm | 4 | prd_generate/tech_design/task_decompose/requirement_validate | 无 |
| lsp | 2 | lsp_definition/lsp_diagnostics | 无 |
| planning | 2 | compact_conversation/todo_write | 无 |
| capability | 2 | use_capability/tool_search | 无 |
| utilities | 3 | best_of_n/ask_user/read_tool_result | 无 |

结论：**18 组中只有 fs_read/fs_write 两组有近似能力；16 组没有任何 Agent 可调用实现**。此外 5 个工具是白名单工作区工具，不具备旧栈完整语义（如 glob/grep 区分、read_image/归档、命令执行、浏览器等）。

运行时层面（HEAD `chiron-engine/src/runtime.rs`）：已有 provider 流、thinking/text、max_steps、approval gate、cancel、edit 参数同步、tool 调用/结果消息；但工具调用按 `for call in &calls` **顺序**执行，无并发工具、无上下文压缩/预算、无跨重启待审批、无幂等重放保护；Agent `model`/`tools` 保存但未作为运行时策略。MCP 客户端虽实现，但未成为 ToolProvider/审批/可见性体系的一部分。

### 5.4 Desktop / 更新 / 原生能力

旧 IPC 的 65 个 channel 按功能分组（用于覆盖比较，不主张做 65 个同名 IPC）：

| IPC 组 | 数量 | HEAD 等价 | 结论 |
| --- | ---: | --- | --- |
| BrowserView（create/navigate/back/forward/state/bounds/network-policy/reload/…） | 16 | 无 BrowserView/嵌入浏览器；CUA 尚未实现 | 未迁 |
| 安全（2FA/Hello/锁定/清数据/token 校验等） | 10 | DPAPI secret、remote token 部分；无 TOTP/Hello/锁/擦除 | 未迁 |
| 设备/配置（mode/API URL/device settings/bridge status） | 8 | local/remote config、连接设置、token；无设备桥客户端/状态页 | 部分 |
| 项目/文件（roots/pick/open/…） | 6 | 固定部署级 workspace；无项目根授权、系统文件选择 | 部分/缺 |
| 桌面壳（tray/unread/global shortcut/Quick Ask/native notify） | 4 | platform 模块有基础但未接 desktop；无 shortcut/Quick Ask | 未迁 |
| 更新（check/install/status） | 3 | update crate/CLI 有；desktop 未调用 | 库就绪、产品未接 |
| 引擎/运行时/系统信息等杂项 | 18 | 本地 service 启动/停止、模型探活、账户等部分 | 混合 |

具体证据：HEAD `chiron-platform` 新增 `tray.rs`、`notify.rs`，但 `git grep HEAD -- rust/crates/chiron-desktop rust/crates/chiron-ui` 无 `TrayService`/`NativeNotifier` 引用；`chiron-desktop/src/main.rs` 除版本常量外无 `chiron_update::service`/更新调用。故“托盘/通知/应用内更新”目前都是**库/模块完成度**，不是用户功能。

### 5.5 安全、2FA、凭据

| 项 | HEAD 实情 | 缺口/风险 |
| --- | --- | --- |
| 密码/会话 | Argon2id + OS 随机盐、token 摘要、Bearer、跨作用域 404、bcrypt 升级、dummy verify | token 轮换、会话/设备管理、持久化/跨实例限流 |
| 本地 owner | local mode 默认可在 loopback 免密 bootstrap；CLI/运行时设置可关；remote 与 server 强制关 | **设置口令后仍可用本地免密**；桌面 UI 未暴露关闭入口；新增 2FA 可被本地路径绕过 |
| 2FA/Hello | HEAD 无 TOTP/恢复码/Hello 后端与 UI 控件（Profile 只显示标签） | 与 main Electron 的 10 个安全 IPC/本地 totp/two-factor/hello 相比缺失 |
| API key | 无用户 API key 创建/撤销/登录；server `api_key_login=false` | 自动化/集成场景缺；main 有 `/api-keys` 页面和旧接口 |
| Provider 凭据 | 注册表仅 `api_key_env` 环境变量名；桌面 fallback 接 DPAPI `credential_ref`；无 UI 输入密钥/加密存储/轮换 | 团队生产密钥托管不完整；不能宣称“密钥管理 parity” |
| 设备密钥/ACL | server 证明/公钥绑定已有；HEAD **无桌面设备私钥/DPAPI 存储**，数据目录 ACL 加固也未实现 | 需在 P0-3 补齐；DPAPI 只防跨 Windows 用户/落盘，不防同用户恶意软件；不能沿用旧栈 0600 文件 PEM 的弱模型，也不得把 DPAPI 宣传成同用户隔离 |
| 更新安全 | 固定指纹 RSA/SHA-256、SHA 校验、防降级、固定 GitHub stable URL、Authenticode 验签工具 | 桌面更新 UI/真实发布/回滚仍需真机证明；NSIS/自签信任不能等同 WinVerifyTrust |
| 审计 | 角色修改/设置 CAS/设备撤销/部分安全路径有审计；非全部审批/密钥/登录事件闭环 | P0-5B 一并设计敏感动作审计；当前 provider 变更/2FA/API key 尚无接口 |

### 5.6 MCP、CUA、设备桥

- **MCP stdio 客户端（HEAD）**：真实、质量较好的底层切片：协议版本 2025-06-18 起、分页 tools/list（上限 50 页/512 工具）、8 MiB 帧、单请求/超时/取消杀子进程、最小环境、白名单、错误脱敏；16 tests。**它不包含**：MCP HTTP/OAuth、server→client sampling/elicitation 之外的能力、`tools/list_changed` 刷新、自动重启、Job Object 进程树、遥测关闭/版本哈希、工具审批映射、`use_capability`、注册表或任何 UI。
- **CUA**：HEAD 无 bundled cua-driver/版本清单/哈希，无本机 host/consent，无远程 `cua.*`；`cua_remote=false`，client/config 的 `cua.enabled=false`、allowed lists 为空（server tests 断言）。远程设计要求的“设备本地 ConsentGate、once/session/permanent、DPAPI 设备密钥、server 不可授予”仍全部是设计，不是代码。
- **设备桥**：本切片是“可连接但不可执行”的控制面：Ed25519 证明、nonce 防重放（DB hash）、票据只存 hash 且单次、audience 绑定、WS 认证/心跳/单连接替换/撤销、设备表/列表/撤销、SQLite v15、server 测试。当前 `DEVICE_BRIDGE_IMPLEMENTED=true`、`DEVICE_MANAGEMENT_IMPLEMENTED=true`、`CUA_REMOTE_IMPLEMENTED=false`；没有 `fs.*`/`cua.*` 处理，capabilities 为空，tickets/hub 只在进程内（单实例）。**P0-3 的最小闭环应该是 fs.read + 设备身份/票据/WS + 桌面端，不是远程 CUA 一步到位。**
- **旧栈对照**：旧 Electron 把远程设备密钥以 0600 明文 PEM 存放（`device-identity.cjs`），旧 Go 有设备票/`/ws/device-fs`/device-cua/device-browser 等；Rust 的目标模型（DPAPI 私钥、票据 hash、设备本地 consent）在安全上更强，但必须真正实现后才能算“超越”，不能拿设计稿当成果。

### 5.7 团队、多端与旧栈退场

- server 是 SQLite 单实例；无 PostgreSQL 后端，`postgres/multi_tenant/team/web_ui=false`。无真实团队邀请、完整 RBAC/配额、团队计费、IM/superagent。
- 团队 Web 仍由旧 Vue 承担；`chiron-web` 是 wasm 客户端，不是完整团队 Web 替代；standalone server 不托管完整的团队页面。
- 设备 hub/ticket 仅进程内，不能多副本；无 Redis/DB 协调；无多设备路由/跨区域。
- 旧栈 307 Go test 文件、457 Python test 文件、241 Vue spec、64 Electron test 文件；这些是回归资产，不能因“Rust 已发 v2”而跳过。B2–B6 删除门禁仍未满足。
- **D-3 的“桌面不导入旧库”已定，不应列为缺口**；但团队若要在 Rust 上承接旧 PG 用户，仍必须另有迁移/回滚演练和有权限的数据映射。

## 6. 并行工作包（尽量文件不重叠）

### 6.1 协作规则：先锁共享热点，再开并行

当前最容易被多 agent 撞坏的文件（只列举，不表示它们都在本轮改动）：

- **Gateway 路由与装配**：`rust/crates/chiron-gateway/src/{router.rs,lib.rs}`；`chiron-server/src/http.rs`。所有新 API 的 merge 点。
- **客户端协议**：`rust/crates/chiron-client/src/{client.rs,http.rs,protocol.rs,lib.rs}`；每个页面/领域都在这里加方法。
- **UI 壳层**：`rust/crates/chiron-ui/src/shell/{shell.rs,pages.rs,sidebar.rs,page_host.rs}`，以及 `pages/mod.rs`、新页面工厂；页面新建必须接这里。
- **桌面组合根**：`rust/crates/chiron-desktop/src/{main.rs,runtime.rs,config.rs}`；device/update/tray/CUA 都要挂载。
- **Agent 发动机**：`rust/crates/chiron-engine/src/{runtime.rs,tool.rs,workspace.rs}`；`workspace.rs` 已有在途搜索/Git 改动，交给当前 owner 收口。
- **迁移**：`rust/crates/chiron-store/src/migrations.rs` 与 schema 编号。当前 HEAD 是 v15；并行改动必须预分配 v16+，禁止同时改同一迁移登记文件。

**建议制度**：每个包只“拥有”自己的新模块/测试；共享装配文件采用 **单 writer + 提交顺序租约**（一个 integrator 合并，其余 agent 提供 diff/接口），或者先做一次轻量接口切分：每个领域提供 `routes_<domain>()`、独立的 client data source trait、独立的路由方法表。不要多人同时编辑同一个 monolith。每包合并前必须更新同一份 parity matrix（P0-0），否则不允许宣称完成。

### 6.2 P0-0：Parity 控制面（先做，半天级，独立文件）

- **目标**：把“追平”从口头目标变成可执行清单。所有 522 旧路由（含澄清的内部路由）、65 IPC、18 工具组/74 静态工具、旧页面和关键测试，都有 `Rust 等价 / 替代设计 / 明确退役 / 待做` 四态之一，且每条指向负责人、实现文件、验收测试。
- **文件**：新增 `contracts/parity/*.json`（或 `contracts/parity` 表）、`chiron-contract` 的 parity 校验单测/工具、CI 步骤；不碰业务 crate。
- **最小交付**：生成可读的总表与 CI 检查：源契约变化或新增无分类行时失败；输出按 P0/P1/P2 的未关闭计数。
- **验收**：522/515、65、18/74、25 views/13 Admin 数量与源一致；任何标记 `done` 的行必须绑定真实测试路径；当前运行应显示大量未完成而不是全绿。
- **依赖**：无；所有包依赖它做完成判定。

### 6.3 P0-1：Agent Runtime + 核心工具体系

- **目标**：把 Rust Agent 从“有工具循环”提升到 main 的主工作能力；本包先交付真正常用的工具与运行时，而不是 74 个空壳。
- **负责 crate/文件**：
  - `chiron-engine` owner A：`src/runtime.rs`、`src/tool.rs`、`src/approval.rs`、`tests/runtime.rs`，新增 `src/tools/{shell,web,git,jobs,context...}.rs`；不改 Chat UI。
  - ToolRegistry 的注册走新增的 `src/tool_catalog.rs`/扩展接口；`src/workspace.rs` 因现有在途搜索/Git 改动由当班 owner 收口，其他 agent 只 add。
  - `chiron-cli` 的可选工具暴露与 Smoke 测试；`chiron-gateway/tests` 的端到端工具审批用例（不抢 gateway 主逻辑）。
- **最小真实交付**：一个真实回合中，模型可调用 `shell_exec`（工作区 cwd、超时、进程树清理、审批）、`web_fetch`（SSRF/重定向/大小限制）、`git_status`/`git_diff`（只读）、`run_in_background`/`job_output`/`job_kill`/`job_list`、`todo_write`，并具备可验证的并行只读工具/上下文上限/取消/一次性审批。Agent Profile 的 model/tools 在运行时被执行层强制（模型选择按 profile；工具白名单再叠加用户启停与应用层拒绝）。
- **验收测试**：
  1. 临时真实工作区里跑命令、写文件、取消、超时；断言无孤儿进程、无越界文件、无跨会话数据。
  2. 真实 HTTP stub 触发多工具调用；只读工具并发结果/顺序/事件不丢不重；写工具仍需审批；审批 edit 后参数与历史一致。
  3. Linux? Windows 优先：Windows 上 Job Object/进程树、shell 引号/UNC/保留设备名/长路径；SSRF 私网、重定向、大响应拒绝。
  4. 重启/取消后无重复副作用；profile 工具白名单/模型实际生效；工具错误对模型是脱敏短文本、对 UI 是稳定 code。
- **依赖**：P0-0；在途 workspace 搜索/Git 先落盘/交接（不要新建第二套 workspace 实现）。MCP/CUA 后续复用这里的 `ToolProvider`/审批抽象。

### 6.4 P0-2：MCP 接入 + 本地 CUA Host

- **目标**：用户能在产品内配置 MCP，并让内置 CUA 在“本地同意”后真正执行；不把 MCP/CUA 变成只供测试的库。
- **负责 crate/文件**：
  - MCP lane：`chiron-engine/src/{mcp.rs,mcp_tools.rs}`（新增适配）、`chiron-gateway/src/plugins.rs` 或新增 `mcp.rs` 与路由、`chiron-store` 新迁移、`chiron-ui/src/pages/plugins.rs`；`chiron-client` 新 DTO 文件；共享 router/client 由 integrator 合并。
  - CUA lane：新建 `rust/crates/chiron-cua`（解析固定相对路径、版本/hash、telemetry disable、MCP 子进程/Job Object、工具清单、ConsentGate 持久化接口）；`chiron-desktop/src/cua.rs`（新文件，host 生命周期）；`chiron-platform` 复用 DPAPI；UI 同意页/设置页（新 `pages/cua.rs` 或 Settings 分区）；`resources/cua-driver/win32-x64/*` + 许可/哈希清单（当前 HEAD 无资源）。
- **最小真实交付**：
  - MCP：Plugins 页可添加一个 stdio server（显式绝对路径/参数/最小 env，禁 `.cmd/.bat/.ps1`），连接后展示工具清单，按用户启停；Agent 通过固定 `use_capability`（或等价的稳定代理工具）发现/调用，调用前走审批与工具启用过滤；失败/超时/协议错有稳定错误；不自动把所有工具塞进全局 schema。
  - CUA：懒启动 cua-driver，先校验版本/哈希、执行 `telemetry disable`、连接 MCP，注册设备本地能力；首次调用显示真实参数摘要并选择 `once/session/permanent`；拒绝/撤销立即生效；`credential=isolated`/`network=offline` 整批拒绝；退出杀进程树。
- **验收测试**：
  1. `mcp_test_server` 的真实行/页/错误/退出/超大帧；工具调用审批与取消；MCP 工具不能绕过 Plugins 启停；配置不含密钥明文。
  2. CUA 二进制缺失/哈希错/版本错/telemetry 关闭失败都不启动；真实 cua-driver 的 tools/list 超过 64 KiB 分页仍可用；Driver 崩溃不重放副作用。
  3. UI：同意卡在前台，拒绝/永久/会话/撤销均可复现；服务端伪造 approve 不执行；隔离/离线策略在“列表/调用”两层都拒绝；管理员/Elevated 运行、锁屏/UAC 安全桌面按策略拒绝，退出后无孤儿 UIA 进程。
  4. 审计：调用/拒绝/撤销记录只含必要参数哈希/脱敏信息；不把服务端原文、驱动 stderr 或敏感参数写日志。
- **依赖**：P0-1 的工具/审批/能力接口；P0-5B 的凭据/审计接口（可先用 DPAPI 现有能力）。CUA 远程另由 P0-3 接。

### 6.5 P0-3：设备桥数据面 + 远程 CUA

- **目标**：remote 模式能真实连上服务端，桌面端能认证、注册、列/撤销设备、执行设备文件读；远程 Agent 能经设备本地同意后调用 CUA。**服务端永不回落为本机执行**。
- **负责 crate/文件**：
  - 协议 lane：新建 `chiron-device` crate（`client`/`server` feature，封住协议帧、证明/票证类型、错误码、DeviceHub 接口）作为客户端/服务端的单一实现；不要继续把协议复制在 server 私有模块和 desktop 里。
  - Server lane：`chiron-server/src/{device.rs,device_contract.rs,new_device_ops.rs}`、`http.rs` 路由、`chiron-store` 新迁移（设备/项目映射/ops 审计）；控制面已有代码保留，不要重写票据/证明。
  - Desktop client lane：在途的 `chiron-client/src/devices.rs` 收口；新增 `chiron-desktop/src/device.rs`（设备身份/DPAPI key/ticket helper/WS client/reconnect）、`chiron-platform/src/secret.rs` 的 DPAPI 设备 key 能力。
  - UI lane：Settings 连接与设备分区（`chiron-ui/src/pages/settings.rs` 已改过，需与 owner 串行）、设备状态/撤销；授权 UI 与 P0-2 CUA 共用。
  - 远程 CUA：`chiron-server` 的 `cua.list/cua.call` 路由/隧道、桌面 `cua.rs` 的 consent 结果回传；`chiron-engine` 只将 `provider=client` 项目的 CUA 路由给对应设备。
- **最小真实交付**（按顺序）：
  1. 设备客户端：DPAPI 保存 Ed25519 私钥；申请 ticket；WS 连接/心跳/重连；服务器 list/revoke；断线/401/撤销的可观察错误；单实例。
  2. `fs.read`：设备本地用户明确授权的 root，服务端只持有不透明 `root_id` 和项目内相对路径（不接受绝对路径作根）；list/stat/read/hash 只读操作；路径越界/符号链接/UNC/敏感目录/离线/撤销 fail-closed；设备本地 UI 显示授权范围。
  3. `cua.list`/`cua.call`：服务端按 `(tenant,user,project,device)` 路由；设备端执行 P0-2 ConsentGate；离线/撤销/隔离/策略过期拒绝；服务端不能代替同意；结果不自动重试。
- **验收测试**：
  1. 真实双进程/双机（server + desktop）远程回合：设备上线→ticket→WS→文件读；设备离线错误 `device.offline`，撤销后 401/403 且连接关闭；跨租户/跨用户 404。
  2. 重放 proof/nonce、过期/复用 ticket、错误 audience、key_id 不匹配、token 撤销、重复连接替换；票据经 `Authorization`+subprotocol，不在 URL；审计/日志无票据。
  3. CUA：服务端发起调用但设备拒绝/超时/撤回授权/离线，结果分别稳定可辨；设备同意绑定 tool/session/project/server 与参数哈希，执行一次后不因 WS 重连重放；服务端伪造“同意”无效；服务端本地绝不启动 cua-driver。
  4. 桌面 UI 不显示假在线；列表/撤销反映 DB 真值；多副本暂不支持必须显式报错/部署约束，不能让第二副本假装共享状态。
- **依赖**：P0-2 的 CUA host/ConsentGate；P0-1 的能力抽象；P0-5B token/会话安全。控制面已存在，优先补数据面，不要另起一套协议。

### 6.6 P0-4：Chat 日常闭环 + Workbench 收口 + SessionMap 起点

- **目标**：让用户能在 Rust 版完成“带附件聊天、工具审批、恢复；看代码、搜索、Git、终端、还原”；移除回旧栈的日常理由。
- **负责 crate/文件**：
  - Chat lane：`chiron-ui/src/{chat.rs,composer.rs,shell/chat_view.rs}`、新附件组件；`chiron-gateway/src/{agent.rs,session.rs,new_attachments.rs}`、`chiron-store` 迁移、`chiron-client` 新文件/方法；读取 `chiron-ui` messages 定稿类型。
  - Workbench lane：`chiron-engine/src/workspace.rs`（现有在途 owner）、`chiron-gateway/src/workspace.rs`、`chiron-ui/src/pages/workbench.rs`、`chiron-gateway/src/router.rs`（integrator 合并）；新增 checkpoint/diff/terminal 模块；UI 的搜索/Git/终端/检查点。**不要和第二 writer 同时改在途 workspace 文件。**
  - SessionMap 先在 P1 另包，避免 56 条路由把 P0 拖成多周项目；但 P0-4 要设计项目/会话/检查点数据模型，给 SessionMap 用。
- **最小真实交付**：
  - Chat：附件从真实上传（图片/文本）到消息存储、模型输入和历史重放；待审批/运行中状态在刷新/重启后的明确恢复语义（恢复等待或安全失败，绝不静默重跑工具）；断流重连不重复消息；工具并行与上下文预算在 UI 可见/可取消；回复重试只在无副作用时重放或明确提示。（当前简单回复重试已存在，需保留并扩展。）
  - Workbench：真实搜索、Git status/diff/log/commit/branch（按策略审批）、终端（先一次性命令，再 PTY）、检查点/还原与漂移检测；严格限制 workspace root；把部署共享根问题写成明确项目/用户隔离模型，至少不向普通用户暴露跨用户工作区。
  - 新建/删除/重命名文件与冲突检测可由 Workbench 包按优先级补齐，不能以“只读”冒充。
- **验收测试**：
  1. Chrome/Edge 真实 E2E：上传→发送→流式→审批→取消→刷新恢复；附件大小/类型/跨用户 404；重连无重复消息/工具。
  2. Workbench 真实临时仓库：搜索命中、二进制/超大/越界拒绝、Git 状态/差异/提交审批、分支与还原；检查点回滚后文件字节级一致；终端取消杀子树。
  3. Windows 真机中文路径/长路径/换行/大文件/符号链接；无宿主绝对路径泄漏；跨用户/租户工作区隔离测试。
  4. 现有 Chat/UI 回归全绿；更新 parity matrix。
- **依赖**：P0-1 工具/审批/取消；P0-0；在途 workspace 搜索/Git 先收口；SessionMap 另包依赖本包的项目/检查点模型。

### 6.7 P0-5：桌面生产壳、更新与账户安全（可拆两条文件不重叠子线）

**5A 桌面壳/更新**（P0-5A）：

- **目标**：Electron 桌面用户的可见能力不退化：托盘、原生通知、更新检查/确认/下载/安装/回滚、启动/失败/版本信息；Quick Ask/全局快捷键/BrowserView 可随后补，但“更新/通知/托盘”必须 P0。
- **负责文件**：`chiron-platform/src/{tray.rs,notify.rs}` 接线及新增 `hotkey.rs`/`quick_ask.rs`（P1）；`chiron-desktop/src/{new_tray.rs,new_update.rs,main.rs,runtime.rs}`；`chiron-update` 复用；`chiron-ui` 新 `pages/update.rs` 或 About/更新卡、Settings 入口；`chiron-ui/shell` 与 `page_host` 由 UI integrator 合并。
- **最小真实交付**：启动检查签名更新；用户确认后显示下载进度并 SHA/签名校验；失败保留当前版本；安装/重启用 updater；启动健康失败自动回滚；托盘显示 unread 与打开/退出；真实 DB 通知事件触发原生 toast。更新需要在桌面 `main.rs` 初始化，不可只留 CLI。
- **验收**：
  1. Windows 真机用已签名旧/新版本和测试 manifest 完成 check→download→install→relaunch 与 kill/断电故障注入→rollback；错误签名/哈希/网络/磁盘不足均不破坏当前版本；不得静默安装。
  2. tray/unread 与 DB/SSE 真值一致；通知权限拒绝/关闭/点击会话；退出/二次启动单实例；更新期间不丢未提交内容。
  3. 真实 NSIS 安装/升级/卸载；旧 Electron 安装/数据不被触碰（D-3 新数据根）；旧栈仍可回滚。
- **依赖**：`chiron-update` 已完成；P0-0；真实签名密钥/Release 环境（外部依赖）。CUA 包体可能使 ≤40 MB 目标失效，需先做产品决策，不能用缩水版隐藏。

**5B 账户安全/2FA/API Keys**（P0-5B）：

- **目标**：补齐 main 的账户安全表面并堵住 local owner 旁路，为 remote/团队复用。
- **负责文件**：`chiron-gateway/src/{auth.rs,new_two_factor.rs,new_api_keys.rs}`、`chiron-store` 迁移、`chiron-client` 新安全模块、`chiron-ui` Profile/Login/Settings 安全区或独立 `pages/security.rs`、`chiron-platform/src/hello.rs`（Windows Hello）与桌面 compose 的一个 hook；`router.rs` 由 integrator 合并。
- **最小真实交付**：TOTP 注册/校验/禁用 + 一次性恢复码；登录第二因子；Windows Hello（仅在真实 Windows 可用时展示，绝不假）；用户 API key 创建/哈希存储/列表/撤销/权限范围；会话/设备列表与全部撤销；token 轮换与审计；本地 owner 在设置口令/2FA 后默认关闭或需明确用户在设备上重新启用，remote/server 永不开放。
- **验收**：
  1. RFC 6238 测试向量与时钟漂移；同一 code 重放拒绝；恢复码单次使用；恢复/禁用流程不锁死账号；secret/恢复码不明文持久化、不写日志/API。
  2. API key 只显示一次明文；DB 只存 hash；撤销/过期/跨用户立即失败；scope 最小化；role 403；生成/撤销审计。
  3. 真机 Windows Hello 成功/不可用/取消/锁屏；local owner 与 2FA 的所有组合测试（尤其“已设密码仍免密”回归）；远程 server 的 local bootstrap 强制关闭。
  4. 登录限流（至少 server 单实例可观察，团队再持久化/共享）；并发 token 轮换无旧 token 继续可用；审计无敏感值。
- **依赖**：P0-0；P0-3 的设备列表 UI 可复用；P0-2 的 DPAPI/ConsentGate。与 P0-3 可并行，但同改 `settings.rs`/`router.rs` 时串行。

### 6.8 P1 工作包（P0 推进时可以先起基础，但不要抢 P0 关键路径）

1. **P1-1 知识摄取/检索管线**：新建 `chiron-index` 或 `chiron-knowledge` 管线模块；`chiron-store` 新表、`chiron-gateway/src/knowledge.rs` 路由、`chiron-ui/src/pages/knowledge.rs`；真实上传→解析→分块→FTS/向量→引用→检索→权限。验收：真实 PDF/Markdown 文件、向量/语义查询、删除级联、重试、隔离、引用可追溯。依赖 P0-1 jobs/嵌入 Provider 策略。
2. **P1-2 Memory 自动化**：`chiron-engine` 自动抽取/摘要/冲突、store、gateway、UI；测试用真实 stub 回合驱动；保留/导出/清理。依赖 P0-1 上下文与模型预算。
3. **P1-3 Media 完整管理**：文件夹/标签/移动/复制/冲突/属性/缩略图/签名/分享/分块；UI 与 API 真实。依赖 P0-1 上传/下载策略，不与 P0-4 附件共用未定接口前先定义 `Attachment`/`MediaAsset` 边界。
4. **P1-4 Market/Plugins/Agents/Skills 生态**：远程 source/CRUD、Plugin 安装/卸载/升级、签名信任、MCP HTTP/OAuth（P0 是 stdio）、Agent 异步运行/历史/取消/共享、Skill 动态工具/沙箱。文件分别归 `chiron-gateway/{market,plugins,agents,skills}.rs`、UI 对应页、新迁移；每页一个 owner，避免同时改 `router.rs`。依赖 P0-2、P0-5B。
5. **P1-5 Admin/Billing/Onboarding/公共页**：Admin 9 个分区、Billing 价格/预算/导出、Welcome/Onboarding、StartupCenter、Invite/Share/Schema/404、独立 ChangePassword；文件拆页面模块，`page_host.rs` 由 UI integrator。依赖 P0-5B 的权限/审计、P1-1 的知识配置。
6. **P1-6 SessionMap**：旧 56 条路由对应的项目/会话/分支/节点/检查点/导入导出；需要项目模型与图视图（GPUI Canvas）。依赖 P0-4 的项目/检查点模型；先交付读取/本地树，再协作/导入。不要把它塞进 P0-4 而拖慢 Chat/Workbench。
7. **P1-7 BrowserView/Quick Ask/快捷键/语音**：WebView2 Popup/内嵌 BrowserView（16 IPC 功能矩阵）、Quick Ask、全局快捷键、语音输入/转写；依赖 P0-5A 桌面壳和 P0-2 CUA 决策。BrowserView 需要明确 WebView2 依赖和包体目标。
8. **P1-8 测试/性能/可观测性**：把 307/457/241/64 旧测试资产做“映射/移植/退役”表；Windows 真机矩阵、CUA/更新/设备安全故障注入、perf baseline M1。该包不是“锦上添花”，是 Gate 证据链的所有者；文件可新增 `rust/crates/chiron-bench`、tests/fixtures、CI。

### 6.9 P2 工作包

- **P2-1 团队服务端**：PostgreSQL 后端、真实多租户/RBAC/邀请/配额、登录限流跨实例、审计、团队 Web 托管、部署升级；`chiron-store` 新 PG 实现/迁移、`chiron-server`、`chiron-web`；验收真实 PG 集成、并发、跨租户、邀请/会话/回滚。
- **P2-2 多端/多副本**：设备票/连接共享（Redis/DB/内部总线）、多副本路由、项目能力绑定、IM/superagent、ACP；依赖 P2-1 和 P0-3。
- **P2-3 旧栈退场**：并按 B2–B6 门禁逐批删除；不得在当前阶段做（旧栈是唯一回滚与团队承接路径）。

### 6.10 依赖顺序（最短关键路径）

```text
P0-0 parity spine（并行起点）
  ├─ P0-1 Agent runtime + tools ──► P0-2 MCP + CUA local ──► P0-3 device data plane / remote CUA
  ├─ P0-4 Chat/Workbench（Chat 可先做附件；Workbench 接在途 search/git 后）
  ├─ P0-5A desktop shell/updater（可并行）
  └─ P0-5B security/2FA/API keys（可并行；与 P0-3 共享设备 UI/审计接口时串行）
P1-1/2/3 依赖 P0-1 的 job/context；P1-4 依赖 P0-2；P1-5 依赖 P0-5B；P1-6 依赖 P0-4 数据模型。
P2-1 依赖 P0-5B 的安全/租户基础；P2-2 依赖 P0-3 与 P2-1；B2–B6 依赖全部门禁。
```

**建议的“五条并行线”正好是：**P0-1、P0-2、P0-3、P0-4、P0-5（5A+5B 两条文件不重叠子线）。P0-0 由 lead/integrator 兼任；P1 仅用空闲算力提前做不依赖 P0 的部分。

## 7. 什么叫“追平 main”，什么叫“超越 main”

### 7.1 追平 main（可验证定义，不是“页面都打开”）

> 追平 = 当前 main 用户可用的每个产品能力，都有 Rust 等价物（或经过产品负责人签字的明确退役），并且每个等价物有真实调用链、自动化验收与独立证据。

必须同时满足：

1. **契约与能力清单 100% 有处置**：522 条旧 HTTP 路由（515 个唯一 method+path）、65 个 IPC、18 工具组/74 静态工具、25 个顶层 view/13 个 Admin 命名路由、关键旧测试文件，逐项映射到等价/替代/退役/未做；未做为零，或退役有明确产品批准。**不允许以“架构升级所以先不做”替代。**
2. **P0 能力全部真实可用**：Agent 运行时/常用工具、MCP/CUA 本地、设备桥数据面/远程 CUA、Chat 附件与恢复/Workbench 搜索/Git/终端/检查点、桌面壳/更新、2FA/API key/local owner 安全。不能用 mock driver、空表、假 toast、内存假在线、假 2FA 标签。
3. **页面 100% 对齐**：旧 25 顶层 view 及 13 个 Admin 子路由对应的用户流程，要么在 Rust 中有真实页面/流程，要么经批准退役；当前缺失的 Welcome/StartupCenter/Invite/ChangePassword/UserApiKeys/Prices/SessionMap/Share/Schema/404 均需关闭；旧内部路由可按功能合并，不做兼容壳。
4. **团队/多端不丢**：旧 main 的团队 Web/多租户/RBAC/邀请/配额/IM/超级代理/多设备能力必须有 Rust 路线；如果只承诺 Windows 单机产品，必须把“桌面追平”和“团队追平”分开签字，不能把大版本号写成“全量追平”。P2 不能默默消失。
5. **真实测试资产达标**：
   - 全 workspace `cargo test`、fmt、clippy、rustdoc、client+web wasm 通过；本次 HEAD 的 1506 个测试属性不是通过证据，需在一次干净构建中给出实际 passed/failed/ignored。
   - 旧安全关键行为测试全部有 Rust 对等测试（路径/权限/租户/审批/票据/更新/隔离/凭据至少覆盖旧栈对应测试）；旧测试文件有排期映射，而不只是“新代码单测通过”。
   - Chrome/Edge 真实浏览器 E2E：所有页面真实 client 调用、真实动作；无 FakeClient 作为页面验收数据源；逐步补齐桌面真实窗口/Win 真机。
   - Windows 真机：安装器、冷/热启动、IME/RTL/高 DPI、托盘/通知、更新/回滚、CUA 授权/撤销、2FA/Hello、非管理员权限、断网/离线。
6. **安全与合规门槛**：外部/内部安全测试无 High/Critical 未关闭；跨租户 404、路径/符号链接、SSRF、MCP 子进程、CUA 同意/隔离/撤销、更新签名、密钥不落日志；许可证/SBOM/依赖审计通过。
7. **性能不退化且基线冻结**：先冻结 main 的启动/内存/包体/页面切换/网关/工具调度基线；Rust 至少达到“同口径不劣于旧栈”；M1 的 10× 目标单列到“超越”，不得以“Rust 很快”替代数据。
8. **可回滚地切 main**：见 §7.3；未签字的旧栈不得删除。

### 7.2 超越 main（至少有量化证据，不以功能数量堆砌）

“超越”必须是以下全部满足，而非某个单一指标：

1. **先满足 7.1 的全部追平条件**（没有 parity 就没有超越）。
2. **性能达到 PRD 的本地目标/至少 10×（同机、同数据、冻结基线）**，并有报告：
   - 冷启动 `≤1.5s`、热唤起 `≤300ms`、稳态 RSS `≤150MB`、常驻 1 个可执行进程（链树按 PRD 口径）；
   - 10,000 条消息约 50MB 转录 120 FPS / P99 帧 ≤8.3ms；页面切换 P99 ≤16ms；10MB/200K 行文件打开 ≤300ms、单键 P99 ≤8ms、10MB 搜索 ≤50ms；
   - 网关 ≥50k RPS（8 核回环）/P99 ≤2ms；10k SSE；工具调度 P99 ≤2ms；存储落库 P99 ≤5ms、分页 P99 ≤20ms。
   - **包体冲突**：PRD ≤40MB 与内置 CUA 三件套约 55.8 MiB 冲突。必须由产品决策：保留内置并正式修订目标与报告，或采用不破坏离线可用性的分发方案；**不得一面写 ≤40MB、一面静默超标**。
3. **安全超越可验证**：至少做到并证明
   - 设备私钥不再以旧栈 `0600` PEM 明文落盘，改 DPAPI/受保护存储；
   - 设备票据只存 hash、一次使用、绑定 audience/tenant/user/device/project/token digest、不进入 URL；撤销/重放/离线/跨租户自动测试；
   - CUA 的设备本地 ConsentGate（once/session/permanent/拒绝/撤销）生效，服务端不能代替同意；隔离/离线策略整批拒绝；
   - 2FA/API key/会话撤销/无密码本地旁路关闭策略通过攻击性测试；无 High/Critical 未关闭。
4. **可靠性超越**：24 小时或 N 轮 soak + 崩溃/断电/断网故障注入：消息零丢失/零重复、工具副作用不重复、待审批不会静默执行、更新失败 100% 回滚、退出无孤儿 CUA 进程；关键指标写入发布证据。
5. **产品体验增量**：统一单进程/单客户端、remote/local 同 UI、能力自查 truthful（`/v1/meta` 不虚报）、真机托盘/通知/更新无 Electron 依赖；如果声称“超越”，至少列出一项 main 没有且用户可见的能力（例如可审计的设备本地 CUA 同意模型/更严格 fail-closed），并给真实 E2E。

### 7.3 切 main 前门禁（严格建议）

因为 main 是 HEAD 祖先，**“git 切 main”是快进，不会删旧栈**；但默认分支是团队/发布入口。建议不要把“快进可做”与“可宣布追平”混为一谈：

**Gate M（可选：只是把默认分支指针移过来）** — 仅在以下全满足时考虑，且不得宣传为产品追平：
- 工作树干净、HEAD CI 全绿、旧栈（Electron/Vue/Go/Python）构建与旧 CI 仍绿；
- P0-1～P0-5 的桌面/账户基础完成，旧栈仍是默认发布路径/可回滚；没有 P0 已知回归；
- `main`/`origin` 分支保护、tag `pre-main-switch-<date>`、双轨构建与发布脚本明确；旧栈不删除；
- 不在同一提交里合入旧栈删除或契约大改。  
  这是**工程门禁**，不是“追平/超越”声明；考虑到本次目标，建议直接采用下面的 Gate R。

**Gate R（推荐：宣布 gpui-kit 为主力/追平并超越后再切 main）** — 必须全满足：
- [ ] 7.1 的追平清单 100%（含 P0/P1/P2 产品范围；若团队范围另签，必须写清并保留旧团队生产路径）。
- [ ] 7.2 的超越指标与证据通过（至少性能/安全/可靠性三类，不能只交“功能多”）。
- [ ] 全量测试、真实浏览器、真机安装/升级/回滚、CUA 安全用例、团队 PG/多租户（如纳入）全部有一次干净结果；P0 安全缺陷零未关闭。
- [ ] 旧栈仍保留且可回滚；不在切 main 的同一 PR 删除旧代码/旧 CI/旧发布链；B2–B6 删除另开批次并重新过门禁。
- [ ] 所有 P0 页面/能力有“真实 UI -> 真 client -> 真 gateway/engine/store”的验收证据；无 FakeClient/空表/假成功。
- [ ] 迁移与不迁移决定书面化：D-3 桌面不导入旧库已确认；若承接团队，PG 迁移/回滚演练必须通过，否则保留旧团队栈。
- [ ] 发布、许可证、支持的 Windows 版本、CUA 包体/许可、签名证书和 upgrade channel 均已确认。
- [ ] 最终由 owner 在 parity matrix 上签字，并把本报告/证据链接入发布说明。

**当前判定**：HEAD 6ea7b6e 不满足 Gate M 的最低桌面闭环（缺 CUA/设备数据面/更新 UI/2FA 等），更不满足 Gate R；不能切 main，也不能删除旧栈。P0 优先级应严格执行，不应先造 P1 页面。

## 8. 立即执行顺序（给 lead 的并发安排）

1. **今天**：建立 P0-0 parity 表；冻结 `main` 基线（522/65/74/25/13）与测试文件台账；给共享文件（router/client/shell/desktop main/migrations）指定单 writer 与合并顺序；把在途 workspace/Git/device/MCP 改动收口到对应 owner，不在同一文件重复开写。
2. **并发五条线**：
   - A: P0-1 Agent runtime + `shell_exec/web_fetch/git_status/git_diff/jobs` 首个真实工具包（不要只加 schema）。
   - B: P0-2 MCP 适配 + `chiron-cua` host/ConsentGate（MCP/CUA 两条文件可拆给两个 agent）。
   - C: P0-3 设备客户端/DPAPI key/fs.read；server 数据面与现有控制面对齐（远程 CUA 等 B 完成后再接）。
   - D: P0-4 Chat 附件/恢复 + Workbench 在途搜索/Git 收口；先做可独立验收的附件/审批恢复，再上终端/检查点。
   - E: P0-5A 更新/托盘接线 + P0-5B 2FA/API key/local owner 安全，两条文件不重叠可并行。
3. **下一波**：P0-2 远程 CUA、SessionMap 数据模型、P1-1 知识管线；等 P0-1 的 ToolProvider 与 P0-5B 的 DPAPI/审计稳定后，再让 P1-4/P2-1 并行。
4. **验收纪律**：所有包用 P0-0 的矩阵标记完成；任何“有库无 UI / 有 UI 无后端 / 有审批卡无停止 / 有设备表无数据面 / 有 meta 无能力”的切片只允许标 `partial`，不能标 `done`。

---

### 附：主要证据索引

- 旧契约与规模：`contracts/http-routes.json`、`contracts/desktop-ipc.json`、`contracts/contract-index.json`、`main:frontend-vue/src/router/index.ts`、`main:python-engine/app/tools/groups.py`、`main:frontend-vue/src/views/**`。
- 旧栈设备安全/2FA/更新：`main:frontend-vue/electron/device-identity.cjs`（0600 PEM）、`two-factor.cjs`、`totp.cjs`、`windows-hello.cjs`、`update-*.cjs` 及其测试。
- HEAD 路由与能力：`rust/crates/chiron-gateway/src/router.rs`（52 声明）、`rust/crates/chiron-server/src/http.rs`（6 server 路由、FeatureFlags）、`rust/crates/chiron-server/src/device_contract.rs`（数据面未实现）、`rust/crates/chiron-desktop/src/main.rs`（remote/local 分支）。
- 工具/运行时：`rust/crates/chiron-engine/src/runtime.rs`（顺序工具循环）、`workspace.rs`（5 工具/审批）、`mcp.rs`（未接线）。
- 未接线证据：HEAD 中 `chiron-platform/src/{tray.rs,notify.rs}`、`chiron-update` 与 `chiron-desktop`/`chiron-ui` 的引用检索；`chiron-gateway/src/plugins.rs`、`admin.rs`、`pages/{workbench,agents,plugins,knowledge,memory,market,profile}.rs` 的模块注释。
- 既有报告：`reports/main-parity-gap-analysis.md`（旧状态）、`reports/production-remote-cua-design.md`（目标安全模型，不作为已实现证据）、`docs/prd-gpui-kit-rewrite.md`、`docs/dsh-visual-redesign.md`。
