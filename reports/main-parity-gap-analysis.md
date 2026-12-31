# Chiron: main 旧栈与 gpui-kit Rust 重写功能差距分析（2026-12-31）

> **Wave 2 时效说明（2026-12-31 晚）**：本文件是较早的差距分析（对应 `V2.270101.1`，Rust 路由/工具数远少于当前 HEAD），仅作历史风险地图。最新机器台账校验为 `python scripts/check_parity.py` → **19 done / 146 partial / 534 pending / 0 retired，open 680**（`--fail-on-open` exit 7）；最新逐条状态与证据见 `contracts/parity/*.json` 与 `reports/main-parity-ledger-2026-12-31.md`。“尚未追平 main”的结论不变。

## 0. 结论

- `V2.270101.1` 已发布且安装可用，但它是 **Rust 桌面基线发布**，功能远未达到替换 `main` 的 parity 门槛；**不得据此把 `main` 切到 Rust 实现或删除旧栈**。
- `main` 的旧栈仍是完整产品：Electron/Vue + Go 网关 + Python 引擎，契约中有 **522 条 HTTP 路由**、**65 个 desktop IPC**；前端有 25 个顶层页面、14 个 Admin 子页、SessionMap 等专用视图。
- `gpui-kit` 的 `chiron-gateway` 当前约 **52 条 `.route(...)` 声明**（部分一条声明含多方法），页面 15 个导航页 + Login，大量为第一切片；Rust 引擎生产工具仅 **list_files / read_file / write_file** 3 个。
- 差距不是“再补几个页面”能解决：缺的是 **Engine 工具体系 / Agent 运行时、完整 Workbench、桌面平台能力、远程设备桥/CUA、知识/记忆/市场/管理后台** 等多个产品面。

> 统计口径：旧路由取 `contracts/http-routes.json` 的 522 条；旧 desktop IPC 取 `contracts/desktop-ipc.json` 的 65 个 channel；Rust 路由数取 `rust/crates/chiron-gateway/src` 中 `.route(` 声明。旧栈路由包含内部/团队/兼容路由，不能全部按“桌面必须 1:1”计入，但可作为覆盖上限与风险地图。

## 1. 按旧 HTTP 路由分组的缺口地图

| 旧路由组 | 旧路由数 | Rust 现状 | 缺口/影响 | 优先级（桌面优先） |
| --- | ---: | --- | --- | --- |
| `admin` | 177 | Users/Audit/角色 + 10 个 runtime settings; 其余分区未做 | Providers/Settings/Personas/Shares/DataStores/Diagnostics/Service/KnowledgeConfig/MarketSources/Deps/Monitor/Database/Redis 等管理能力缺失；旧响应字段/分页/审计也不完全一致 | P1（单机本地只保留必要子集，团队 Admin 放后） |
| `session-map` | 56 | 0 | 项目/节点/分支/检查点/导入导出/画布等整块功能缺失 | P1（桌面工作台核心） |
| `internal` | 25 | 少量内部路由 | 主要是旧 Go↔Python/桌面内部接口，部分属于旧栈专用，不可逐条照搬 | P2（按功能对照，不做兼容壳） |
| `conversations` | 24 | 新 session/messages/turns 子集 | 旧多形态对话提交/分支/流式/恢复/批量操作未覆盖 | P0（核心 Chat） |
| `kb` | 20 | KB/文档 CRUD、关键词搜索 | 上传/解析/分块/索引/引用/检索/配置/权限未做 | P1 |
| `media` | 15 | 列表/详情/内容/上传/删除基础 | 文件夹、标签、移动/复制、冲突、属性、缩略图/另存/签名/分享未做 | P1 |
| `im` | 15 | 0 | IM 机器人/渠道/消息接入整块缺失 | P2（团队/后续） |
| `agent` | 13 | 回合、模型选择部分、approval/cancel | 旧聊天提交/分支/上下文/恢复等未完全等价；工具/预算/上下文策略缺失 | P0 |
| `memory` | 13 | 手动 CRUD/关键词/purge | 自动抽取/摘要/向量/冲突合并/保留/导入导出未做 | P1 |
| `plugins` | 13 | 运行时清单/工具启停 | MCP stdio/http、外部插件安装/卸载/启停/OAuth/allowlist/工具发现/审批/持久化未做 | P0（CUA/扩展能力依赖） |
| `system` | 12 | healthz 及部分 meta/client-config | 版本/系统信息/诊断/运行时环境/服务状态等能力面不足 | P1 |
| `skills` | 11 | CRUD/启停/搜索 + 文本指令注入 | 目录发现/安装/升级/动态工具/沙箱/MCP 技能未做；Market 安装来源仍 manual | P1 |
| `agents` | 10 | Profile CRUD/启停/同步 one-shot + 指令注入 | 异步/取消/历史/模型/工具白名单/共享/导入导出未做 | P0 |
| `auth` | 10 | 登录/会话/profile/password | 2FA/TOTP、Windows Hello、恢复码、邀请/注册、会话设备管理、API Key 认证未做 | P0（桌面安全） |
| `market` | 10 | 本地 JSON 索引/搜索/纯 Skill 安装 | 远程源/来源 CRUD、Plugin/Agent 代码安装、升级/卸载、签名信任未做 | P1 |
| `superagent` | 10 | 0 | 超干事/多代理编排整块缺失 | P2 |
| `sessions` | 7 | 新 sessions CRUD/重命名/删除/消息 | 旧版会话级行为/迁移/兼容差异仍需对照 | P0（大部分已具备，持续 parity） |
| `subagent` | 7 | 0 | 子代理派发/恢复/列表/结果整块缺失 | P1（Agent 能力） |
| `billing` | 6 | usage 聚合/筛选/日桶 | 价格/成本/预算/付款/发票/导出未做 | P1 |
| `git` | 6 | 0 | 状态/差异/提交/分支/还原点全部缺失 | P0（Workbench） |
| `checkpoints` | 5 | 0 | 工作区检查点/还原/漂移检测缺失 | P0（Workbench/安全） |
| `notifications` | 5 | 已读/删除/清空/未读计数 | 系统原生通知/托盘角标/客户端推送未做 | P0（桌面体验） |
| `chat` | 4 | 基础消息/回合 | 旧 Chat 高级行为（附件/上下文/重试/断流等）未完全覆盖 | P0 |
| `uploads` | 4 | 0（Media 仅 JSON base64） | 通用上传/分块/恢复/校验未做 | P1 |
| `api-keys` | 3 | 0 | 用户 API Key 创建/撤销/权限范围未做 | P1（桌面集成） |
| `jobs` / `traces` | 3 + 3 | 0 | 后台任务/追踪/取消/历史缺失 | P1（Long-running Agent） |
| `audio` / `voice` | 2 | 0 | 语音输入/转写/播放链路缺失 | P2 |
| `capabilities` / `onboarding` / `search` / `docs` / `metrics` | 2/2/2/1/2 | 0/部分 | 能力发现、引导、全局搜索、文档、监控指标缺口 | P1 |
| `events` / `health` | 2 / 1 | 事件订阅、健康检查有 | 基本可用；需补更多事件族/诊断 | P1（按需） |

## 2. 页面层：约 25 个旧页面 + 14 个 Admin 子页/专用视图

### 2.1 已有 Rust 页面（均为第一切片，不等于 parity）
Home、Login、Workbench（只读）、Knowledge、Memory、Skills、Agents、Models、Plugins、Market、Media、Notifications、Billing（usage 只读）、Profile、Settings、Admin（Users/Audit）、Chat（内建）。

### 2.2 旧栈有、Rust 当前缺失或不足的页面

| 旧页面/能力 | Rust 状态 | 主要缺口 |
| --- | --- | --- |
| Welcome/Onboarding | 缺失 | 首次启动引导、账号/本地模式选择、模型配置、隐私/遥测等 |
| StartupCenter | 缺失 | 本地栈启动/修复/组件管理/日志/重启 |
| InviteAccept、公开 Share、SchemaMismatch | 缺失 | 团队邀请、公开分享、schema 兼容提示（桌面单机可后置） |
| ChangePassword | 仅 Profile 表单内实现 | 独立路由/强制改密/找回等流程 |
| UserApiKeys | 缺失 | API Key 管理/权限/撤销 |
| Billing/Prices | 仅 usage | 价格、成本、预算、付款、发票、导出 |
| SessionMap | 缺失（56 条路由） | 项目/分支/检查点/节点/导入导出/协作 |
| Admin Monitor/Providers/Settings/Shares/Personas/DataStores/Diagnostics/Service/Knowledge/Market/Deps/Database/Redis | 仅 Users/Audit | 14 个管理分区大面积为空/未做；当前 Rust 已另做 Models/Billing/Settings，但路由/页面未覆盖旧 Admin 全部能力 |
| Media 属性/冲突/菜单/文件夹/标签 | 仅上传/列表/预览/删除 | 完整媒体管理缺失 |

## 3. 桌面平台：65 个旧 IPC vs Rust

旧 desktop IPC 65 个；按功能分组看 Rust 现状：

| 组 | 旧 IPC 数量（示例） | Rust 现状 | 结论 |
| --- | ---: | --- | --- |
| BrowserView（create/navigate/back/forward/state/bounds/network-policy…） | 15 | 无原生 BrowserView/MCP 浏览器工具 | 缺失 |
| 2FA/Hello/锁定/清数据/token 校验 | 10+ | 仅 DPAPI 原语/provider fallback；无 TOTP/Hello/锁屏 | 缺失 |
| 更新（check/install/status） | 3 | `chiron-update` 库/CLI 有；桌面 UI/启动调用/健康回滚未接 | 部分 |
| 设备桥/模式/API URL/设备设置 | 6 | config v2 有 connection 槽（remote 运行时仍未接）；无设备桥 | 部分/缺失 |
| 项目根授权/文件选择/打开路径 | 6 | 仅受限单 workspace；无项目根授权清单 | 部分 |
| 托盘/全局快捷键/Quick Ask/原生通知/语音 | 8+ | 无托盘/无 OS 快捷键/无 Quick Ask/仅应用内通知/无语音 | 缺失 |
| 引擎环境/模型配置/本地后端/组件重启/擦除本地数据 | 10+ | Models/Provider 服务端有；桌面本地栈管理/重启/擦除未做 | 部分 |
| 启动/退出/重启/图形/内存/复制文本/app info | 6 | 单实例/启动/关闭有；其余未做 | 部分 |

## 4. 引擎与 Agent：最大能力缺口

- Rust 仅有受限的 `list_files` / `read_file` / `write_file` 3 个工具；旧 Python 工具目录包含 terminal/shell、git、browser、web、cua_device、sandbox、subagent、jobs、todo、media、memory、kb、skill、code/run、search/ripgrep、use_capability 等几十类。
- 缺 MCP 客户端/服务器、插件进程管理、工具授权/审批策略、沙箱/隔离、长任务、子代理与多代理编排、上下文压缩、预算/步数可配置、工具结果截断、并行工具、断流恢复。
- 知识库没有解析/分块/索引/向量/引用；内存没有自动抽取/摘要/冲突合并；Agent Profile 的 model/tools 字段仍只是配置，未真实生效。
- 这些是“Agent 产品能力”的根，而不是界面细节；补齐后才能承载旧 main 的 Chat/Workbench/Knowledge/CUA/自动化能力。

## 5. 现有已缩小差距的部分（不要回退）

- 新 Rust 网关/存储/客户端/引擎垂直切片：认证、会话、消息、回合、SSE、审批、取消、历史工具回放、Provider 流式、SQLite v1–v14。
- DSH 视觉重构：16 页面槽位/真实 client 接线、主题/语言持久化、Markdown/会话管理、Providers/Agents/Media/Plugins/Notifications 第一切片。
- 类型化运行时设置、CLI `--config`、桌面 config v2、DPAPI 凭据引用、错误/启动日志、SSE 超时/退避/安全 HTTP 默认值。
- V2 发布基础：版本 `2.270101.1`、自签固定信任、NSIS、更新清单/下载校验/离线回滚、`chrdelta-v1` 增量、公开 Release 与安装验证。
- 这些是进一步补齐的地基，不代表上层产品面已完成。

## 6. 快速缩小差距的执行顺序（建议立即按此并行）

### P0-A：桌面生产闭环（直接用户可见）
1. 桌面更新 UI/启动检查/用户确认/下载进度/安装计划/`chiron-updater` 调用、健康回滚与结果 UI（`chiron-update` 已有库）。
2. `remote` 模式：桌面不启内嵌 gateway/SQLite；真实 `HttpChironClient` 连远端 `chiron-server`；DPAPI token 持久化/校验/401 清除；remote 不显示本地 owner 登录；连接设置与 `/v1/meta`+`/v1/client/config` 能力展示。
3. 设备桥 v2 服务端（Ed25519 身份、一次性票据、WebSocket、撤销）+ 桌面设备客户端；内置 cua-driver MCP + 设备本地 consent once/session/permanent、拒绝/撤销/离线与 isolated 语义。
4. 托盘/未读角标、原生通知、全局快捷键/Quick Ask（可先做托盘+原生通知，桌面通知已有真实事件源）。

### P0-B：Agent/Engine 能力
- 工具基线：`edit_file/apply_patch`、`search_files`、`terminal`/受限 shell、`git`（status/diff/commit/checkpoint）、`web_fetch`、browser/CUA bridge、`media`、`memory`、`kb` 检索工具、`todo`、`subagent`、`jobs`。
- MCP 客户端、工具发现/调用、用户审批/allowlist、隔离/沙箱、输出截断/上下文预算、并行工具、重试/取消/断流恢复、token usage 持久化。
- Agent Profile 的 model/tools 生效；Skill 动态工具；attachments/上传。

### P0-C：Workbench 与 Chat parity
- 文件保存/编辑器、搜索、diff、Git、终端、检查点/还原/漂移检测、SessionMap（可先做本地项目/会话树视图）。
- Chat：附件、上下文压缩、并行工具/重试/断流恢复、审批刷新恢复、Markdown 代码高亮、命令面板/快捷键。

### P1：知识/记忆/市场/管理
- Knowledge 上传→解析→分块→索引→向量/引用；Memory 自动抽取/整理/保留；Skills/Market 远程源、Plugin/Agent 安装/升级/卸载、签名信任。
- Admin 分区：Monitor/Settings/Providers/Shares/Personas/DataStores/Diagnostics/Service/Knowledge/Market/Deps；Billing 价格/预算/导出；User API Keys；Welcome/Onboarding；系统原生通知/启动中心。

### P2：团队/跨端/旧栈兼容（不是单机首版阻塞，但 main parity 前需要）
- PostgreSQL `chiron-server`、多租户/邀请/RBAC 完整化、IM/超级代理、公开分享、`chiron-acp`、团队 Web 灰度、旧栈 B2–B6 退役与兼容迁移（用户当前明确不需要旧库迁移）。

## 7. 切换 `main` 前的最低验收清单（建议）

- P0-A/B/C 的每个用户故事都有真实 UI + 真实 API/Engine 调用 + 自动化测试 + 对应旧功能的 parity 断言；不得以第一切片/占位/假数据代替。
- 规则：52 条现有路由和 65 个旧 IPC 各有“已实现/等价方案/明确不做及理由”映射；新增功能有契约/路由测试。
- 真实 Chrome + Edge 页面/动作 E2E、Windows 安装/升级/回滚/卸载/离线/杀软/权限真机验证；CUA/设备桥离线/撤销/拒绝安全用例。
- 性能基线、错误处理、限流/安全、许可证/发布门禁通过；`main` 切换前保留旧栈回滚路径直到新栈稳定。

## 8. 当前判定

**不满足切换 main 的基础要求。** 当前发布的 `V2.270101.1` 是 Rust 桌面可安装基线；下一步应优先完成 P0-A/B/C（更新 UI/remote+CUA、Agent 工具与 MCP、Workbench/Chat parity），再进入 P1/P2。不能因“Rust 已能安装/页面能打开”就把旧 main 替换掉。
