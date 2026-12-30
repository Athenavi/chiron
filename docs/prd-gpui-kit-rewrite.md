# Chiron Rust + GPUI Kit 1.2 重写规划 PRD

| 项 | 内容 |
| --- | --- |
| 文档版本 | v1.2（重写精简稿，替代 v1.1 历史流水稿） |
| 日期 | 2026-12-30（更新 2026-12-31） |
| 分支 | `gpui-kit` |
| 状态 | 执行中：M1/M2 未出口；第四波、配置统一第一波、`chiron-server` 与发布基础第一切片已落地；`V2.270101.1` 已公开发布并通过下载/签名/静默安装验证，但 cloud/设备桥/CUA、应用内更新 UI、真机窗口验收仍待完成；旧 Electron/Vue/Go/Python 栈仍保留，B2–B6 未达删除门禁 |
| 范围 | 全栈 Rust 重写 Chiron；以 `gpui-kit 1.2.0` 重做桌面/Web 前端；分批移除旧栈 |
| 关联材料 | [DSH 执行跟踪](dsh-visual-redesign.md)、[交接文档](overhand.md)、[M0 spike](../reports/m0-spike-report.md)、[DSH 浏览器验收](../reports/dsh-visual-e2e.md)、`contracts/`、https://github.com/longbridge/gpui-kit |

## 1. 执行摘要与当前状态

Chiron 正从旧栈（Electron + Vue + Go 网关 + Python 引擎 + PG/Redis/PageIndex 多进程）重写为单一 Rust 技术栈：桌面端是 `gpui-kit 1.2.0` 原生 GPU 应用，进程内运行网关、Agent 引擎和本地存储；团队服务端复用同一套 Rust 库；Web 客户端由同一 `chiron-ui` 编译为 wasm。三条主线是性能 10×（§4）、DSH 体验重构（§7）和旧栈分批退役（§11）。

目标不是现状。以下状态以 2026-12-30/31 已核对的代码、报告为准；第四波与配置统一第一波门禁已完成，第四波真实 E2E 已完成，两处 UI bug 已复验；`chiron-server` 与 `chiron-update` 第一切片已落地，桌面更新 UI、增量/差异更新、cloud 设备桥/CUA 与真实桌面验收仍在进行。

### 1.1 已建立并验证的事实

- **Rust 工作区**：12 个 crate 已建立并可构建：`chiron-contract`、`chiron-client`、`chiron-cli`、`chiron-desktop`、`chiron-engine`、`chiron-gateway`、`chiron-platform`、`chiron-server`、`chiron-store`、`chiron-ui`、`chiron-update`、`chiron-web`（职责见 §8）。workspace 版本 `2.270101.1`；`gpui-kit` 固定 `=1.2.0`；toolchain 1.100.1，edition 2024，MIT。
- **双端形态**：桌面组合根已有单实例、SQLite、仅回环内嵌网关与优雅关闭，真实客户端经 `HttpChironClient` 访问内嵌网关；Web 端由同一 `chiron-ui` 编译为 wasm 并以同源客户端接入网关。桌面“UI→服务”仍走回环 HTTP/SSE，进程内直连性能路径尚未实现。`chiron-server` 已有第一切片（SQLite、`/v1/meta`、`/v1/client/config`、`init-admin`），PostgreSQL/多租户/设备桥/CUA/Web UI 尚未建立；桌面尚未接入 cloud 模式，也无默认 local-owner bootstrap。
- **DSH 视觉与页面**：第三波已完成 AppFrame/Chat 的 DSH 视觉首版，PageHost 16 个槽位（15 个导航页 + Login）全部接入真实第一切片，Chat 内建。各页真实能力与明确缺口逐页见 [DSH 执行跟踪](dsh-visual-redesign.md) §4.1；**这是“第一切片”，不是完整 parity**。
- **第三波验证**：全 workspace `1177 passed / 0 failed / 18 ignored`（77 个测试套件），`chiron-ui` 379 passed；第三波跟踪记录 `fmt`、`wasm check` 与全 workspace `clippy` 通过。记录见 [DSH 执行跟踪](dsh-visual-redesign.md) §6。
- **真实浏览器验收（`f5699d3`）**：`ca7f142` 修复 wasm 时钟 panic、`f5699d3` 补齐锁文件后，Chrome 153 与 Edge 159 各 **16/16 页、9/9 真实动作**通过（合计 32/32、18/18），0 `console.error`、0 未捕获异常、0 非预期 HTTP 错误（浏览器轮次未复跑全量单测）；认证、偏好持久化、Market 安装、媒体上传、Chat 发送与 SSE 已实际验证。证据：[DSH 浏览器验收报告](../reports/dsh-visual-e2e.md)。同一报告（`f5699d3`）确认：已加载的 Skills 页不会在 Market 安装后自动刷新（0/2 一致性检查）、Settings 的阿拉伯语名称缺字、首载/reload 会并发两次本地 owner bootstrap、Chrome 退出登录的 DELETE 在 204 后被 CDP 标为 aborted 遥测；这些不得被“32/32”掩盖。
- **第四波（代码与门禁完成）**：Chat 会话重命名/删除与助手 Markdown；Profile 真实改名/改密及 Shell 同步；Notifications 删除/清空；Plugins 工具启停（v13，运行时过滤与执行层拒绝）；Models 部署级多 Provider/默认切换（v14，stub 集成验证）；Media 真实文件选择/二进制上传/图片预览与媒体专用请求体上限；Agents 同步运行入口；Market→Skills 缓存刷新；独立安全残留锁恢复。全 workspace **1319 passed / 0 failed / 17 ignored（83 个测试结果套件）**，UI **423 passed**；fmt、全 workspace clippy（`-D warnings`）、rustdoc（`-D warnings`）、client+web wasm 全部通过。第四波 Chrome 153/Edge 159 在 `5d8c655` 的真实 E2E 已完成：各 16/16 基线页、90/90 技术动作；功能/UI 断言 64通过/4失败/8未覆盖；两处 UI bug 已在 `0b67c2a` 真实 Chrome/Edge 复验通过（各 16/16 页、18/18 技术期望、10/10 功能断言；0 console/JS/HTTP/401 错误）[第四波报告](../reports/dsh-visual-e2e-fourth-wave.md) / [修复复验](../reports/dsh-visual-e2e-fourth-wave-fixes.md)。真实桌面窗口/IME 验收尚未完成；逐页能力/限制见 [DSH 执行跟踪](dsh-visual-redesign.md) §4.1/§6。
- **配置统一第一波（2026-12-31）**：按 [配置审计](../reports/config-audit/README.md) 实现类型化运行时设置 API（`GET /v1/admin/settings`、`PUT /v1/admin/settings/{key}`，10 键、CAS/RBAC/审计、热更新与重启标记；无迁移）、CLI `--config` 与旧 env 显式化/路由路径常量退休、Provider/Agent 去 env 门禁（无 env 的 DB 默认 Provider 可驱动回合）、桌面 config v2 + DPAPI provider_fallback + 有界启动/日志、客户端 endpoint+transport policy 与 SSE 退避/安全 HTTP 默认值、UI 偏好持久化与一致化修复。正常 Windows 桌面 0 个必需自定义 env；仅 bootstrap env 与凭证引用保留。待做：数据库 Provider 的 DPAPI `credential_ref`、token DPAPI 持久化、UI local-owner 可见性（capabilities API）、Remote/CUA 运行时、安装器/更新与差异更新。
- **Rust 服务端与发布基础第一切片（2026-12-31）**：新增 `chiron-server`（`/v1/meta`、`/v1/client/config`、健康检查、`init-admin`；无默认管理员/local-owner 免密引导，非回环需反代 TLS，设备桥/CUA 明确 501；22 tests）与 `chiron-update`（固定证书指纹的 RSA/SHA-256 签名清单、仅 GitHub stable URL、防降级、流式下载 SHA-256 校验、离线 apply/回滚；18 tests）。workspace 版本 `2.270101.1`；桌面新数据根 `%APPDATA%\Chiron\v2`、不读取旧 Electron 数据；项目自签 RSA-3072 证书公钥/指纹入库、私钥仅在仓库外；新增 NSIS 安装器、GitHub 草稿 Release workflow（旧 V2 tag 触发收窄）、34 个新依赖及 NSIS/pe-sign 许可原文（[发布报告](../reports/production-release-update-p0-p1.md)、[许可证审查](../reports/production-release-licenses.md)）。全 workspace **1361 passed / 0 failed / 17 ignored（91 suites）**，UI **424 passed**；fmt/clippy/rustdoc/client+web wasm 通过。仍未完成：桌面更新调用/UI、增量/差异更新生成与应用、健康回滚验收、cloud 设备桥/CUA、真实 tag/Release/安装/升级/回滚与 Secrets 配置。
- **V2.270101.1 发布（2026-12-31）**：公开 latest Release <https://github.com/Athenavi/chiron/releases/tag/V2.270101.1> 已发布（tag 源码 `f5a156f`），含签名安装器、payload、更新清单、SHA256SUMS；从 Release 下载后哈希/签名验签、静默安装与安装版 `--version` 均通过，旧 Electron 安装/数据未变。GitHub Actions 该 release run 因 runner 长时间排队被取消，未宣称 CI 绿；证据见 [发布验证记录](../reports/release-v2.270101.1-verification.md)。**此发布不包含 cloud/设备桥/CUA 与应用内更新 UI；仍未彻底完成生产目标。**
- **main parity 差距（2026-12-31）**：见 [main 与 gpui-kit 差距分析](../reports/main-parity-gap-analysis.md)：旧栈 522 条 HTTP 路由、65 个 desktop IPC、25+ 页面/14 个 Admin 子页；Rust 52 条 route 声明、15 个导航页第一切片、引擎 3 个工具。当前明确**不满足切换 main 门槛**；先按 P0-A（更新 UI/remote+CUA/托盘通知）、P0-B（Agent 工具/MCP/上下文/审批）、P0-C（Workbench/Chat parity）补齐，再进入 P1/P2。
- **生产设计与已确认决定**：远程连接设计（[远程连接 + 设备桥 + CUA](../reports/production-remote-cua-design.md)）与发布设计（[发布 + 自签名 + 增量更新](../reports/production-release-update-design.md)）已纳入基线。用户确定首版仅 Windows 单机桌面、直接切 main、版本 `V2.270101.1`；远程后端采用**新建 Rust `chiron-server`**；cloud 模式+设备桥+内置 cua-driver 用户授权是产品功能；项目自签证书固定信任、仅 GitHub Release 作为更新源、启动检查+用户确认并支持增量/差异更新；采用独立新数据根、不导入旧 Electron 数据、不强制 WinVerifyTrust。server/release 已有第一切片；桌面更新调用/UI、delta、cloud/设备桥/CUA、真机安装验收与 GitHub Secrets 配置仍未完成，不得宣称生产就绪。
- **持久化**：第三波集成时 SQLite schema 到 v12（新增 notifications/memories/knowledge/skills/agents/audit/media）；第四波继续追加 v13 `tool_preferences`、v14 `model_providers`，当前为 **v14**。迁移只追加，旧数据保留。
- **旧栈仍在仓库**：`frontend-vue/`（Electron + Vue）、`python-engine/`、`cmd/`、`internal/`（Go）、`pageindex-service/`、`desktop-local/`、`migrations/`（Alembic）均未删除。B1 仅完成两批失效文档引用清理（见 [交接文档](overhand.md)）；B2–B6 因替代能力和灰度门禁未满足，尚未启动删除。仓库现状**不是**“旧栈已删除”。
- **M1/M2 均未出口**：性能基线尚未冻结；真实桌面窗口视觉/IME/高 DPI/RTL、真实外部 LLM、完整页面 parity、团队后端与凭据托管等未完成。M3–M7 的目标见 §12。

### 1.2 明确不得写成完成的事项

- DSH 全部页面：仍为第一切片；Chat 附件、生产级工具、Token 用量持久化、待审批中刷新/重启恢复、并行工具、审批超时/重试、断流重连、真实桌面视觉/IME 等缺口仍在；新增页面能力不得用假数据、空表或假成功冒充。
- 引擎与回合：当前只有受限工作区 `list_files`/`read_file`/`write_file` 工具；无 shell/Git/网络工具；同一条 assistant 消息内多个工具调用顺序执行；真实外部 LLM 端点尚未测试（只有本地 OpenAI-compatible stub 的端到端测试）。
- 安全与团队能力：登录失败限流仅在进程内、按 `AppState`，不跨实例/重启；令牌轮换、2FA/TOTP、Windows Hello、KMS 信封加密/轮换、完整 RBAC/邀请/配额等未完成；DPAPI 令牌迁移/本地凭据托管、安装器/自动更新签名链、导入旧库（`import-legacy`）未落地。部署级 Provider 注册表当前由 `admin:write`（owner/admin）管理，缺独立平台 owner 闸门与 Provider 审计，多租户团队落地前须收窄；密钥仅存环境变量名，无 UI 录入/加密存储/密钥池。详见 §10。
- 迁移与团队存储：旧会话缺少 owner/tenant 时 HTTP 层 fail-closed，需显式认领/迁移；PostgreSQL 后端、团队服务、Alembic 数据的实际迁移演练未完成（§9）。
- 旧栈删除：B2–B6 的门禁全部未满足；在满足 §11.3 前置条件前，不得删除 Electron/Vue/Go/Python/PageIndex 业务代码或旧 CI。

## 2. 背景与现状

### 2.1 旧栈形态（仍在仓库）

```text
Electron + Vue 桌面壳
  ├─ Go 网关（唯一业务入口；HTTP + SSE）
  ├─ Python Agent 引擎（Agent/工具/知识库/记忆/插件/影子工作区）
  ├─ PageIndex 文档索引服务（Python sidecar）
  └─ 本地数据栈（embedded PostgreSQL + bundled Redis）
团队 Web：浏览器 → TLS/反代 → Go 网关 → Python 引擎 + PostgreSQL + Redis
```

### 2.2 主要问题

- 进程树大：Electron/Chromium + Go + Python + PG + Redis + PageIndex 抬高冷启动、常驻内存、包体与安装成本。
- 链路长：UI → Go → Python 的 HTTP/JSON/SSE 多次序列化与转发，工具调用/事件扇出计入本地开销。
- 前端老化：Vue + Ant Design Vue + 自研工作台受 DOM 与 Markdown 重解析限制，难以利用 GPU 原生虚拟化、编辑器与无障碍能力。
- 维护面大：JS/TS、Go、Python、C、PowerShell 多语言与多套依赖/CI 并行；历史文档与注释重复堆积。

### 2.3 本轮范围的前提

1. 性能与体验的收益来自本地可控路径（进程、渲染、存储、调度）；不修改上游 LLM 生成速度或公网延迟（§4.3）。
2. `gpui-kit 1.2.0` 是唯一 UI 运行时，不引入 React/Node 作为第二套 UI；DSH 仅作视觉/交互参照，不是 Chiron 依赖（§7）。
3. 旧栈删除是“替代并验收后”的结果，不是重写的前置条件，也不能与重写同批混乱提交（§11）。
4. 数据与凭据迁移、安全隔离是发布门禁，不能用演示数据绕过（§9、§10）。

## 3. 目标、范围与非目标

### 3.1 目标

| 编号 | 目标 | 衡量 |
| --- | --- | --- |
| G1 | 全栈 Rust：桌面、网关、引擎、存储、平台能力与插件/工具均以 Rust 实现 | 最终仓库无 Go/Python/JS 运行时业务代码，仅少量构建/发布/校验脚本（§11.4） |
| G2 | 性能 1000%：本地可控指标相对旧版 ≥10× 或达到绝对上限 | §4 指标表 + M1 冻结基线 + 发布前回归报告 |
| G3 | 用 `gpui-kit 1.2.0` 重做前端，体验不低于旧版并显著提升 | §7 设计与逐页 parity；DSH 验收门槛 |
| G4 | 功能 parity：桌面核心能力 + 团队 Web 能力 | 旧路由/功能对照表逐项验收；数据可迁移；不得以第一切片代替 |
| G5 | 分批移除旧栈，不长期双维护 | B0–B7 门禁（§11）全部满足、CI 绿、无残留引用 |
| G6 | 安全与兼容不退化 | 数据迁移干跑/回滚、凭据/权限/审计/更新链测试（§9、§10） |

### 3.2 范围

- **桌面（Windows 优先）**：原生窗口、单实例、托盘、全局快捷键、通知、Quick Ask 小窗、DPAPI、Windows Hello/2FA、自动更新、安装器（NSIS 或自研）、高 DPI、中文 IME、RTL。
- **桌面内嵌栈**：进程内网关（兼容 HTTP/SSE）、Agent 引擎、本地存储/SQLite、事件总线、受限工作区文件工具；后续文件系统/Git、终端与工作台、文档预览。
- **团队模式**：Rust 网关 + 引擎独立部署（PostgreSQL 权威、Redis 可选）、TLS/反代、多租户/RBAC、审计、配额、IM 机器人、市场。
- **Web 客户端**：`chiron-web` 以 `gpui-kit` wasm 构建，复用 `chiron-ui`，由网关静态托管；无本地 OS 能力，页面为桌面子集。
- **CLI / ACP**：`chiron-cli` 与 `chiron-acp` 的 Rust 实现替换旧 `cmd/chiron*`（`chiron-acp` 尚未建立）。
- **旧栈移除**：Electron/Vue/Go/Python 及其测试、构建、打包、文档与冗余注释的**分批删除**。

### 3.3 非目标

- 公有 SaaS 运营（公有云多租户运营、HA 编排、计费平台）、不可信第三方代码执行市场；私有部署内的多租户与 RBAC 仍在范围内。
- 不做上游 LLM 生成速度、外部 API 往返与用户网络延迟的 10× 承诺。
- 不追求首发跨平台：Windows 优先，macOS/Linux 在 M6 跟进。
- 不引入新的外部数据库/中间件品类：团队沿用 PostgreSQL（Redis 仅可选）；桌面本地用 SQLite（D-1）。
- 不集成 `gpui-shell`（JS 扩展宿主）作为脚本插件运行时；若未来支持，须单独立项，因其与“全栈 Rust”冲突。
- 当前 PRD 是实施规划，不是功能已完成声明；任何“完成”须有测试/报告证据。

## 4. 性能目标：1000% 的量化定义

### 4.1 口径

“性能提升 1000%”指：在 **M1 冻结**的同机、同数据集、同操作脚本基准报告上，§4.2 标为 `≤1/10` 的指标相对旧版实测基线至少改善 10 倍；无上界指标（帧率、并发、吞吐）以绝对目标 + “无掉帧/无本地瓶颈”衡量。结果写入 `reports/perf-*.json`，每次发布对比；回归 >5% 须告警/拦截，关键阈值不达标不得发布。旧版基线迄今尚未冻结，这是 M1 出口阻塞项（模板见 [perf-baseline-template.md](../reports/perf-baseline-template.md)）。

若某项旧版基线已接近理论极限，该项改为“不低于旧版 + 绝对上限达标”，在报告中说明，不计入 10× 加权；不得静默降低目标。

### 4.2 指标表

| 维度 | 指标（测量方法见附录 B） | 新目标 | 性质 |
| --- | --- | --- | --- |
| 启动 | 桌面冷启动：进程创建 → 主窗口首帧可交互 | ≤1.5s | ≤1/10 |
| 启动 | 热启动/唤起窗口 | ≤300ms | ≤1/10 |
| 资源 | 稳态常驻内存：空载 + 打开 1 个会话，整棵进程树 RSS 之和 | ≤150MB | ≤1/10（基线校准） |
| 资源 | 常驻进程数 | 1 个可执行进程（内嵌 tokio 线程） | 绝对 / ≥8× |
| 资源 | 空闲 CPU（无流式回合、窗口在前台） | ≤0.5% 单核 | 绝对 |
| 包体 | Windows 安装包体积 | ≤40MB，且较旧版下降 ≥80% | ≥10×（基线校准） |
| 包体 | 安装耗时 / 增量升级包大小 | ≤15s / ≤10MB | ≥10× 目标 |
| 渲染 | 页面切换（Chat ↔ Workbench ↔ 设置）到首帧 | P99 ≤16ms | ≤1/10 |
| 渲染 | 10,000 条消息、约 50MB 转录滚动 | 120 FPS，P99 帧耗时 ≤8.3ms | 绝对上限 |
| 渲染 | 流式 token 追加（含 Markdown 增量与自动贴底） | 单帧 ≤2ms，P99 帧 ≤8.3ms，无累积延迟 | 绝对上限 + ≤1/10 本地开销 |
| 编辑 | 打开 10MB / 200K 行文件到可编辑 | ≤300ms | ≤1/10 |
| 编辑 | 单键输入（200K 行 + syntect 高亮） | P99 ≤8ms | 绝对上限 |
| 编辑 | 10MB 文件文本搜索（有/无匹配） | ≤50ms | ≤1/10 |
| 表格 | 1,000,000 行 DataTable 虚拟滚动 / 排序 | 120 FPS / 排序 ≤300ms | 绝对上限 |
| 网关 | 单机 8 核回环 `GET /v1/healthz` 吞吐与延迟 | ≥50k RPS，P99 ≤2ms | 吞吐 ≥10× 旧基线（基线校准） |
| 网关 | 1 个事件源 → 1,000 订阅者扇出 | P99 ≤5ms（进程内 ≤1ms） | ≤1/10 |
| 网关 | 并发 SSE 连接 | ≥10,000 | 绝对目标 |
| 引擎 | Agent 工具调度本地开销（mock LLM 零延迟） | P99 ≤2ms | ≤1/10 |
| 引擎 | token 流从引擎到 UI 首字节额外延迟 | P99 ≤1ms（进程内通道） | ≤1/10 |
| 存储 | 会话消息落库 P99 / 会话分页 P99 | ≤5ms / ≤20ms | 绝对目标 |
| 工程 | 增量 `cargo check`（sccache 命中）/ CI 全流程 | ≤10s / ≤15min | 工程效率 |

### 4.3 达成路径与诚实边界

- 手段：去掉 Electron/Chromium/Node，GPUI 原生渲染；桌面单进程内嵌 gateway/engine/store，UI 与服务经进程内 channel/trait（当前仍走回环 HTTP/SSE，是待完成项）；SQLite WAL/预编译语句/批量写/FTS5；流式分片按帧合并、`MessageScroller` 虚拟化与仅重建脏 entity；gpui-kit Editor/DataTable/virtual_list；`Arc<str>`/`Bytes`/借用解析与 release LTO/strip；启动懒加载与后台预热；`criterion`/端到端 perf 脚本 + CI 回归；sccache/nextest。
- **10× 不适用于**上游 LLM 生成、外部 API 往返与用户网络；这些端到端指标承诺本地引入开销 ≤5% 或约 ≤1ms，报告须拆分本地与上游耗时。
- 首帧/首次索引可能因建库与导入旧数据慢于稳态；基准以稳态为准，冷迁移单独测量。
- GPU 驱动显存不计入 RSS；发布时注明测量口径（任务管理器/`Get-Counter`/`typeperf`）。

## 5. 总体架构

### 5.1 目标形态

```text
桌面（单进程可执行，Windows 优先）
  GPUI 主线程（gpui-kit 1.2.0：Dock/Editor/DataTable/Markdown/Chart）
     │ 进程内 channel / 共享 Entity（性能路径；当前以回环 HTTP 实现）
  tokio runtime
     ├─ chiron-gateway（axum；回环兼容/自动化）
     ├─ chiron-engine（Agent 循环、Provider、工具、审批、压缩、记忆、知识等）
     ├─ chiron-store（SQLite WAL/FTS5；本地文件/对象存储；迁移）
     ├─ chiron-platform（DPAPI、托盘、快捷键、通知、单实例、更新、路径守卫）
     └─ EventBus（tokio broadcast/watch；按 tenant/user/session 作用域过滤）

团队（规划中，尚未建立）：
  chiron-web(wasm) ── TLS/反代 ──► chiron-server（chiron-gateway + chiron-engine 库）
                                      └─ PostgreSQL 权威；Redis 可选（多副本）
```

### 5.2 桌面、Web 与团队模式差异

| 维度 | 桌面（Windows 优先） | Web / 团队模式 |
| --- | --- | --- |
| 运行形态 | 原生 GPUI + tokio 单进程；内嵌 gateway/engine/store | 浏览器加载 wasm；同一 `chiron-ui` 的页面子集；后端为远端 Rust 服务 |
| OS 与窗口 | 单实例、托盘、全局快捷键、通知、Quick Ask、自动更新、安装器、文件对话框、多屏/高 DPI/IME | 无本地 OS 能力、无托盘/快捷键/安装器、无本机文件系统；依赖浏览器能力，需处理 WebGPU/WebGL 降级 |
| 数据与服务 | 本地 SQLite；回环内嵌网关；离线可用为设计目标（当前仍需本地服务就绪） | 服务端 PostgreSQL；无本地库；认证与数据均经网关；Redis 可选 |
| 认证 | 回环本机 local owner 引导 + 口令登录；DPAPI/Windows Hello/2FA 为桌面目标 | 服务器账号、邀请、RBAC、2FA/TOTP；不提供 local owner 引导；当前浏览器验收未把令牌写入 storage/cookie |
| 工作区/工具 | 可注入受限工作区工具；后续终端/Git/文件编辑/富媒体 Popup | 仅通过服务端 API 访问工作区；无宿主文件/终端；同一页面动作可能有权限与范围限制 |
| 富媒体 | Markdown/Chart/Editor 原生；PDF/Office/Mermaid/KaTeX/3D 可用 WebView2 独立 Popup（Windows 限制：不能覆盖在 GPUI 内容上） | 原生 Markdown/Chart；无 WebView2 Popup/Office 嵌入；按 §7.4 降级 |
| 构建 | `gpui-kit 1.2.0` 原生；Windows WebView2 边界约束 | `gpui-kit` wasm（不启用 `web-threads`）；`gpui_platform_web` 输入补丁 |
| 版本/发布 | 签名安装包、差异更新、appId/更新通道（D-3） | 随服务端静态托管；浏览器 smoke 覆盖 Chrome/Edge（Firefox/Safari 未验收） |

### 5.3 数据与存储路径

- **决策 D-1**：桌面 SQLite（WAL、prepared statements、FTS5、内嵌迁移）为默认；团队 PostgreSQL 16+ 为权威存储，复用旧 schema 语义并以 sqlx migrations 重写。桌面不运行独立 PG/Redis；Redis 仅团队可选。
- `chiron-store` 定义领域仓储与事务；SQLite 已实现到 v14（第四波新增 `tool_preferences`/`model_providers`）；PostgreSQL 后端仍是目标。桌面/团队领域模型同构，SQL 方言隔离。
- 检索：桌面 SQLite FTS5 + `sqlite-vec`/`hnsw_rs`，团队 PostgreSQL `tsvector`/`pgvector`；PageIndex 文档管线在 M4 前可由 Python sidecar 过渡，M4 起以 Rust 解析 + 本地嵌入（`ort`/`candle`/`fastembed-rs` 评估）替代。当前 DSH 知识页仅关键词检索，不是向量检索。
- 旧数据导入与兼容见 §9；任何不在新存储中的数据迁移完成前，不删除旧实现。

### 5.4 回合、SSE、审批与工具语义

- **契约事实源**：`contracts/*.json`（HTTP 路由、desktop IPC、frontend API paths、SSE families、versioned）由 `chiron-contract` 内嵌/校验；Rust 常量、测试与契约必须同步。当前是兼容子集，不宣称旧路由全量 parity。
- **事件与 SSE**：SSE `version=2` 保持 7 族事件；每个回合恰好一个终态；事件按 seq 顺序；`EventScope` 必须带 tenant，可选 user/session，不存在无作用域 publish/subscribe；未认证、越权或 lag 后均不得泄漏。支持可选 `session_id` 收窄与 `Last-Event-ID` 重连；wasm 用 fetch 流式读取，不依赖 EventSource。HTTP 最终响应为准，SSE 可更早提供增量；长回合需显式调大客户端超时（当前客户端默认 30s 小于网关 300s 默认超时，是已知风险）。
- **持久化顺序**：事件先成功落库再发布；落库失败则取消 runtime 并 fail-closed；回合、assistant/tool 消息、run_events 保持一致。启动时遗留 running 回合恢复为 failed（幂等，带完成时间与错误）。
- **回合执行**：同一 `(tenant,user,session)` 同时只允许一个 active/收尾回合，冲突返回 409；Provider 未注入返回 503，Provider 失败在回合状态中如实报告；回合超时/取消可配；取消/失败保留用户消息与可重试语义。`thinking` 增量只用于过程展示，不写入最终 assistant 消息、不落库。
- **审批**：票据按 `(tenant,user,session,tool_call)` 隔离、进程内一次性；支持 approve/reject/edit，edit 必须带合法 JSON object。审批事件保留原始参数供审计；edit 后同步本轮/持久化 assistant `tool_calls.arguments`，避免“原调用 + 编辑后结果”的不一致。历史工具卡只读；待审批票据不持久化、无列出 pending approval 的 GET 路由，刷新/重启不恢复待审批（已确认缺口）。
- **工具**：工具注册表默认空，网关不内置危险工具；桌面/CLI 共用受限工作区工具：`list_files`/`read_file` 免审批，`write_file` 需审批、原子写；路径 `safe_join` + canonicalize 防越界/symlink/junction，读/写/列表有大小与深度限制；工作区不可用时禁工具但服务继续启动；不提供 shell/网络/删除工具。工具调用结果与参数进入消息 API/客户端，UI 摘要只是显示截断、不等同脱敏。
- **凭据与输出**：Provider 密钥不落日志/config，错误与输出做脱敏；消息/回合 API 只按角色投影白名单工具字段（`tool_calls` 的 id/name/arguments、tool 的 `tool_call_id`/`is_error`），原始 metadata 与未知键永不序列化；损坏或角色不匹配 metadata 安全回退，旧消息不伪造工具字段。更多语义以契约、crate 测试和 [DSH 跟踪](dsh-visual-redesign.md) §4.1 为准。

## 6. 技术基线：gpui-kit 1.2.0 与构建

- `gpui-kit = "=1.2.0"`（[rust/Cargo.toml](../rust/Cargo.toml)）；升级须独立 PR + 回归 + 性能对比。桌面/Web 统一用 `chiron-ui`，不另起 UI 运行时。
- 关键 features：`gpui-pre`（官方 GPUI 0.3.0）、`component`、`assets`、`syntect`、`decimal`、tree-sitter 语法；测试/dev 才启用 `inspector`/`test-support`/`driver`。`chiron-web` 必须 `default-features = false`，不启用 `web-threads`，保持 stable 工具链可构建；`gpui-fast` 仅作为 D-2 A/B，不改变默认配置。
- **本地输入补丁**：`gpui_platform_web 0.3.0` 的整段替换共享前缀缺陷由 `rust/vendor/gpui_platform_web` 的选区受限 UTF-16 `diff_input` 修复（15 项 diff 单测，vendor 共 22 项）；来源/许可证/维护说明见 [PATCHES.md](../rust/vendor/gpui_platform_web/PATCHES.md)，浏览器回归见 [browser-e2e-input-fix.md](../reports/browser-e2e-input-fix.md)。仅适用于该版本，升级 gpui/gpui-kit 时须评估上游、重跑回归并考虑删除 vendor。
- Release profile：`lto = "fat"`、`codegen-units = 1`、`strip = "symbols"`、`panic = "abort"`（M1 验证 gpui-kit 兼容性）；dev 依赖提高优化以降低交互延迟。工具链固定 `1.100.1`；tree-sitter 直接依赖须与 gpui-kit 1.2 使用的 0.27 对齐（或仅用重导出）。
- 关键依赖域（现状/规划）：`tokio`/`axum 0.8`/`tower-http`/`hyper`；`reqwest`+rustls；`serde`/`serde_json`；`sqlx`/`rusqlite`；`argon2`+`bcrypt 0.19`（兼容旧摘要）；`windows` 平台 crate、`tray-icon`、`global-hotkey`、`single-instance`、`notify`；终端 `alacritty_terminal`/`wezterm-term` + `portable-pty`；`git2`/`ignore`/`grep-searcher`/`similar`；`pulldown-cmark`/`pdf-extract`/`ort`/`fastembed`（文档与嵌入）；`tracing`；测试 `nextest`/`insta`/`criterion`/gpui-kit driver/`proptest`；供应链 `cargo-deny`/`cargo-machete`/`cargo-audit`。未使用或未验证的依赖不得写成已集成。

## 7. 前端体验重构与 DSH 设计

### 7.1 设计来源与边界

- 保留 **Chiron** 名称与现有品牌图形；DSH（DeepSeek Harness）仅是视觉/交互参照，不引入 React/Node，不复制 DSH 品牌字体/图标/源码；参考克隆不入库、不入构建。
- 视觉契约以 [DSH 执行跟踪](dsh-visual-redesign.md) 的 DSH 参照与实现为准；旧 `zcode-skin.css`/Geist 视觉描述若冲突，以 DSH 为准；功能、安全与数据契约仍以本 PRD 为准。
- GPUI 不能等价实现的效果（`backdrop-filter`、`corner-shape: superellipse`、CSS anchor positioning、浏览器滚动条皮肤等）必须列为明确降级与验收差异，不称“像素完全一致”。
- 设计质量与视觉验收不得降低现有 Chat 状态机、SSE/审批/取消/历史回放、i18n、鉴权与数据安全门槛。

### 7.2 应用壳层与交互

- 采用 DSH 三栏 AppFrame：Sidebar / Center / 可选 Rightbar；侧栏 280（264–420 可调，rail 56，<1024 折叠，<768 抽屉）、Header 76、内容列/Composer/气泡/流程行等几何按跟踪文档 §2、§5 核对。PRD 不重复视觉数值，避免与跟踪文档漂移。
- 组件使用 `gpui-kit 1.2.0` 能力：Dock（分割、嵌套、底部 dock、Tab 变体/拖拽/溢出、可序列化恢复）、Editor（signature help、重命名、snippet、正则查找替换、多光标、行操作、括号/Inlay Hint、`replace_ranges` 原子编辑、Ctrl+Shift+Z）、DataTable（固定列、列宽记忆、多选、范围复制、`fill_column`）、Chart（含 RadialBar/Scatter/Candlestick）、TextView/Markdown/HTML（嵌套安全降级）、MessageScroller、表单/选择器、AppMenuBar（Alt/F10）、Dialog/AlertDialog（危险操作 Danger）、Sheet/Popover/HoverCard/Tooltip/Notification、AccessKit。
- Command Palette（`Ctrl+K`/`Ctrl+Shift+P`）覆盖页面跳转、会话切换/新建、模型/主题/语言、工作台面板、Git 操作与设置；标题栏/菜单/快捷键（含 `Ctrl+N`、`Ctrl+P`、`Ctrl+Shift+F`、`Ctrl+B/J`、`Ctrl+\``、`Ctrl+,`、`Esc`）与 RTL 逻辑属性统一走 token/守卫。
- 拖放：文件到 Chat/工作区、Tab 重排、拖入 Dock；状态保存：窗口位置/尺寸/最大化、Dock/标签/分栏、主题/语言/字号、按会话滚动位置。Inspector（无障碍树/焦点/元素拾取）仅 dev/诊断构建。
- 工作台目标：文件树、tree-sitter+LSP 编辑器、Diff（统一/分栏、字符级）、Git 提交历史/暂存/分支/还原点、项目搜索（`grep-searcher`/`ignore`）、终端（PTY + 自研渲染）、文件预览；影子工作区默认写影子，apply 前漂移检测与还原点。上述能力尚未达到，不得用占位页代替 M3 验收。

### 7.3 页面矩阵与 parity

| 分组 | 页面/能力（parity 基线） | 当前状态 |
| --- | --- | --- |
| 核心 | Home、Chat（会话列表/搜索、转录、流式、工具/审批、附件、Markdown）、Welcome/Onboarding、Auth（登录/邀请/改密）、Workbench、Quick Ask、SessionMap | Chat/Home/Login/Workbench 等有真实第一切片；其余目标见 §12 M3/M4 |
| 个人与扩展 | Knowledge（库/文档/设置）、Memory、Skills、Agents、Plugins/MCP、Market、Media、Notifications、Billing/Prices、Models/Providers、Profile/API Keys、Settings | 第三/四波每页有真实第一切片与明确缺口，逐页见跟踪文档 §4.1；不是完整 parity |
| 管理后台 | Admin：Monitor（overview/performance/queue/cache）、Providers、Users、Audit、Shares、Personas、Settings、Diagnostics、Service、DataStores、Knowledge、Market、Deps | 当前仅 Users/Audit 等有限真实能力；其余分区未做或明确标注 |
| 公共/异常 | `/share/:id`、`/s/:token`、`/schema-mismatch`、404/403 等只读与异常页 | 未达 parity；匿名渲染与安全边界须单独验收 |
| 团队 Web | 上述页面的 wasm 子集，隐藏本地 OS 能力 | 与桌面共用 `chiron-ui`；不是桌面能力的简单等价，按 §5.2 与 §7.4 降级 |

**逐页验收规则**：每个导航页必须有真实 client 调用与可用动作；未实现动作必须明确不可用/说明原因，不得假成功、静态假数据或空表冒充；缺口按 [执行跟踪](dsh-visual-redesign.md) §4.1 和后端契约补齐并测试。键盘、焦点、无障碍、RTL、加载/空/错误/流式/审批/历史卡状态逐项验收。

### 7.4 富媒体与能力缺口

| 类型 | 方案 | 限制 |
| --- | --- | --- |
| Markdown/HTML/代码/表格/普通图表 | gpui-kit 原生 | 优先全原生；深层嵌套按 1.2 安全降级 |
| Mermaid | 方案 A：`gpui-webview` 独立 Popup（本地打包 mermaid.js）；方案 B：Rust 受限图形解析（M4 评估） | Windows WebView2 覆盖其窗口边界，不能覆盖 GPUI 内容，只能独立窗口/Popup |
| KaTeX 数学 | M4 评估 Rust 排版或 WebView2 Popup；先源码/纯文本降级 | 与 Mermaid 同限制；Web 无 Popup |
| PDF | 原生 `pdf-extract` + 页面图片（`pdfium-render`/`mupdf` 评估）或 WebView2 Popup | 优先 Popup 保真 |
| Office/文件预览 | WebView2 Popup，对齐旧 file-viewer 能力 | 仅桌面独立窗口 |
| 3D/WebGL/地图/复杂可视化 | WebView2 Popup；不内嵌主界面 | 仅桌面独立窗口 |
| 视频/音频 | `gpui-kit speech` 仅 TTS；播放器自研或 Popup（评估） | 非核心，M3 后评估 |
| 终端 | 自研 `chiron-term`：`alacritty_terminal`/`wezterm-term` + GPUI 绘制 + `portable-pty` | 最大自研项，M3 预留缓冲 |
| 会话地图/节点图 | 自研 GPUI Canvas 节点图，替代 Vue Flow | 键盘可达；缺口可降级为列表/简化视图 |

### 7.5 设计系统质量守卫

旧前端质量脚本等价为 Rust 测试/守卫，不得在重写中静默删除：z-index token 唯一有序；主题 token 契约与全主题 parity；motion token 与 `reduce_motion`；字号阶梯 ratchet；i18n key 存在/未使用检查；无障碍 `accessibility_id`/角色/焦点顺序；转录贴底/用户上滚锁定；RTL 逻辑属性与 `ar` 快照。

### 7.6 验收门槛与当前未过项

- 累计门槛：token/主题浅深齐全、对比度与映射测试；几何按 DSH；1440×900 Chat 与 DSH 参考并排、浅/深、长文本、RTL、窄视口、加载/空/错误/流式/审批/历史卡逐项、截图与 JSON 入库；hover/focus/active/disabled/loading、键盘、Modal 焦点、展开/收起、复制反馈、reduced-motion；每个导航页真实接线与不可用项如实说明；桌面/Web 均构建，真实桌面窗口启动/hydration 与 Chrome/Edge E2E 有证据，测试/fmt/clippy/wasm/rustdoc 通过。详细门槛见 [跟踪文档](dsh-visual-redesign.md) §5。
- **当前未过**：真实桌面窗口视觉/IME/高 DPI/RTL、Firefox/Safari、DSH 新 UI 的审批/取消/历史回放/失败重连等浏览器覆盖（见 [DSH 浏览器验收报告](../reports/dsh-visual-e2e.md) §8 的未覆盖项）；不得把页面可达等同于全部交互验收。

### 7.7 桌面集成（目标）

单实例、托盘与徽标、全局快捷键、系统通知、Quick Ask 无边框小窗、自启/更新、安装器与签名验签、窗口位置/多屏恢复、中文 IME、RTL、高 DPI（100%/125%/150%）、DPAPI 令牌、Windows Hello/2FA；这些需在 Windows 真机验收并纳入 M1/M5/M7 的出口检查。当前仅完成部分基础（单实例、本地服务启动等），其余不得宣称完成。

### 7.8 主题、排版、动效、无障碍与 i18n/RTL

> **DSH 覆盖声明**：本节旧的 zcode-skin/Geist 视觉描述已被 [DSH 执行跟踪](dsh-visual-redesign.md) 取代；主题色、字体栈、字号/行高、圆角、间距、动效以 DSH token 与实现为准。功能、安全、数据契约仍按本 PRD。

- 主题：默认 Chiron Dark/Light，跟随系统；保留 gpui-kit 主题预设能力但不强制一次性开放全部预设；新组件消费 DSH 语义 token，必须保留 alpha 的渲染用 `rgba()`，不得复用会丢 alpha 的旧 `color_u32()`。
- 排版：DSH 系统字体栈 + 等宽；正文 14/24、控件 14/22、流程/工具摘要 13/20–24、小信息 12/18、微标签 11/14、代码 11/19（以 token 为准）；品牌字标可沿用现有品牌资产。
- 动效：100–300ms 阶梯、`cubic-bezier(0.4,0,0.2,1)` 等统一 token；全局尊重 reduced-motion。
- 无障碍（AccessKit）：全键盘可达、焦点环/顺序、按钮/输入/树/表可访问名称与 `accessibility_id`、`LiveRegion` 播报流式回合/通知、对比度核对；DSH 已知偏离须记录在主题文档/测试，不降低旧门槛。
- i18n：保留 `zh-CN`、`en-US`、`ar`；`ar` 启用全局 RTL；文案以编译期资源/表管理，保留 key 存在/未使用守卫；gpui-kit 内置组件文案独立。高 DPI/多显示器与 IME 在 M1 验收。

## 8. Workspace 与模块规划

### 8.1 现有 12 个 crate（已建立）

| crate | 当前职责（以代码为准） | 关键测试 |
| --- | --- | --- |
| `chiron-contract` | 内嵌/校验 `contracts/*.json`；DTO、SSE 事件族与版本校验 | 契约/版本测试；不依赖网络 |
| `chiron-client` | UI 与服务调用 trait；native HTTP/SSE 与 wasm fetch/SSE；认证、会话、消息、回合、审批、事件订阅、偏好等 | 真实 gateway 跨 crate 集成；wasm check |
| `chiron-cli` | `serve`（SQLite、回环默认、可选 OpenAI 兼容 Provider、`--web-dir` 同源静态托管、`--workspace`）、`migrate`、`health`；非回环需显式开关 | 本地 stub 审批 E2E；只做这三类命令 |
| `chiron-desktop` | 组合根：GPUI 窗口、tokio runtime、单实例、SQLite、内嵌回环网关、client 注入、优雅关闭 | 启动/hydration、生命周期测试；真实窗口视觉待验收 |
| `chiron-engine` | AgentRuntime、Provider 抽象、OpenAI-compatible 流式、工具注册表、审批门、取消/步数限制、受限工作区工具 | 单测/契约/本地 SSE stub 端到端 |
| `chiron-gateway` | axum 路由、Bearer 鉴权、RBAC、会话/消息/回合/SSE、审批/取消、登录限流、SQLite 适配、静态托管 | 路由/鉴权/租户隔离/限流/回合集成测试 |
| `chiron-platform` | Windows/OS 能力（单实例、路径/更新等）；当前部分能力未完成 | 平台 mock 单测 + 真机 smoke（待补） |
| `chiron-server` | 独立远程服务器第一切片：配置/启动、`/v1/meta`、`/v1/client/config`、健康检查、`init-admin`、共享 gateway API；SQLite；无默认管理员/local-bootstrap；设备桥/CUA 仅 501 占位 | 22 tests（真实 HTTP/SQLite/配置/权限）；PostgreSQL/多租户/设备桥/CUA 未做 |
| `chiron-store` | 仓储 trait、SQLite 适配与迁移（当前 v14）、作用域隔离；PostgreSQL 后端待建 | 临时库集成/迁移/作用域测试 |
| `chiron-ui` | DSH/旧主题 token、组件/图标、AppShell/AppFrame、Chat 状态机、16 槽 PageHost 页面、i18n、设计守卫；桌面/wasm 共用 | UI 单测 + 组件/页面测试（当前 424）；driver 集成待补 |
| `chiron-update` | 版本映射、固定证书指纹的签名更新清单、GitHub stable manifest 检查、下载 SHA-256 校验、离线 updater/回滚、Authenticode 固定证书验证 | 18 tests；桌面更新 UI/调用与 delta 未接 |
| `chiron-web` | wasm 入口、构建脚本/产物、同源 `HttpChironClient` 注入、静态资源 | wasm check + 浏览器 smoke（Chrome/Edge） |

### 8.2 规划中但尚未建立

`chiron-core`（纯领域模型；当前领域类型分散在现有 crate）、`chiron-acp`（ACP 适配）、`chiron-bench`（criterion/基准占用）、`chiron-term`（可选终端模型/渲染）尚未建立。`chiron-server` 仅第一切片（SQLite；PostgreSQL/多租户/设备桥/CUA/Web UI 未做）。以上不得在状态/路线图中写成已存在。

### 8.3 依赖方向

`chiron-core`/`chiron-contract` 为底层；`store`/`gateway`/`engine`/`platform` 依赖它们；`client` 依赖 contract/core；`ui` 依赖 client/contract，不直接依赖 store/engine/platform；`desktop` 与 `web` 依赖 ui 与各自后端。拆分 `chiron-core` 时保持方向，不把平台/网络依赖带入 UI 或 contract。

## 9. 数据模型与迁移

- **Schema 来源**：旧 PostgreSQL schema（`migrations/` 的 Alembic 版本链，迁移前核对实际 head）是语义基线，重写为 Rust `migrate!`；桌面 SQLite 与团队 PostgreSQL 保持同构领域模型（字段/枚举一致，SQL 方言隔离）。当前 SQLite 已追加到 v14（v13 `tool_preferences`、v14 `model_providers`）；只追加迁移、旧数据保留；PostgreSQL 侧未完成。
- **领域对象**：租户/用户/角色/权限、会话/消息/回合/运行事件、项目/影子工作区/manifest、知识库/文档/块/索引、记忆/摘要/冲突、技能/Agent Profile/插件/MCP/市场条目、审计/用量/价格、设置/KMS 引用、分享/通知/媒体、设备/票据等。
- **旧数据迁移（`chiron-cli import-legacy`，尚未实现）**：读取旧 PG/`config.json`/DPAPI token/本地文件 → 干跑生成映射与校验报告（条数/校验和/密钥引用，不打印秘密）→ 导入 SQLite/新 PG（幂等、可断点续跑）→ 失败回滚且不破坏旧库（旧栈只读保留一个版本周期）。
- **兼容**：`config.json` 路径与键兼容读取；DPAPI 令牌解密迁移；旧 bcrypt 摘要登录兼容并在成功登录后升级为 Argon2id（失败保留旧摘要、下次重试）；SSE `version=2` 与 7 族事件保持。旧会话无 owner/tenant 时当前 HTTP 层 fail-closed 不可见，需显式认领/迁移方案，不得伪造归属。
- **迁移测试门禁**：每个 migration 的 up（如支持 down）与幂等测试；迁移前后 compare 脚本；M2/M5 各一次真实数据干跑；团队 PG 数据迁移演练与回滚演练通过后才能删旧实现。未通过前 B5/B6 不得删除相关模块。
- 权限/审计：迁移只读旧库、凭据不落日志；新存储按 tenant/user/session 作用域访问；跨作用域读写一律失败。当前 SQLite 的作用域 API 已具备，旧 API 仅保留兼容并标记弃用。

## 10. 安全与合规

| 域 | 强制要求 |
| --- | --- |
| 唯一入口 | 团队模式所有业务请求经网关；桌面默认不暴露网络端口，回环兼容端口仅绑定 `127.0.0.1` 并使用随机令牌；引擎不接受外部直连；进程内能力用 capability/权限封装 |
| 认证/授权 | JWT/session cookie、Bearer；RBAC 与管理员角色映射、邀请/改密、2FA/TOTP、Windows Hello；口令用 Argon2id + OS 随机盐，令牌/资源 id 用 CSPRNG，令牌表只存 SHA-256 摘要；失败响应不泄露账号存在性；登录失败限流；旧 bcrypt 仅作兼容登录并升级；本地 owner 免密引导只限可信回环/显式允许场景，非回环部署不默认开放 |
| 凭据 | Provider 密钥信封加密（KMS 可插拔）、DPAPI 本地存储、密钥池/轮换、secret 脱敏与阻断、`no_retention` 模式；密钥不进日志/config/错误响应/浏览器 storage/cookie |
| 隔离 | `credentials=isolated` 禁用浏览器/代理工具；`network=offline` 拦截外呼；命令/Git 走沙箱或本机隔离；影子工作区默认写影子，apply 前漂移检测与还原点 |
| 路径/SSRF | 文件工具 `safe_join`+canonicalize、批准根路径、打开路径守卫；出站走受控客户端/允许列表，禁止用户输入直连内网 |
| 多租户/RBAC | 用户、会话、消息、事件、偏好、媒体等按 `tenant_id`+`user_id` 隔离；越权统一 404；管理员操作补审计；SSE 仅向已认证且作用域匹配的订阅者发送 |
| 审计 | 审批、密钥、登录、租户/角色、设置变更等敏感操作写审计；不记 prompt 明文与原始秘密 |
| 供应链 | `cargo-deny`（许可证/漏洞/重复）、`cargo-audit`、锁文件；更新包签名与验签；`THIRD_PARTY_NOTICES.md`/`licenses/` 随依赖更新 |
| 输出/渲染 | 转录/预览中和 secret；Markdown/HTML 安全渲染（深层嵌套安全降级）；WebView2 Popup 隔离、CSP/导航白名单 |
| 第三方许可 | gpui-kit Apache-2.0（文档 CC BY 4.0）、GPUI/Zed 许可、Lucide 及实际使用字体/资产登记 |

**当前已实现（以报告/测试为准）**：Argon2id+OS 盐、CSPRNG 令牌/资源 id、令牌 SHA-256 摘要、Bearer、最小 RBAC、会话/消息/事件按 tenant+user 作用域隔离、跨租户 404、`EventScope` 必需 tenant、未知/无口令账号 dummy Argon2 时序均衡、bcrypt 0.19 对 `$2a$`/`$2b$`/`$2y$` 的兼容升级、登录失败进程内限流、Provider API key 脱敏/fail-closed、SSE 作用域过滤、消息响应白名单工具字段。

**已知边界（不得宣称已闭环）**：登录限流仅进程内/每 AppState，重启/多实例不共享，无全局 IP 限流；同 NAT/反代共享 identifier 桶，随机 identifier 仍可消耗 Argon2 CPU；bcrypt 升级为尽力写回，SQLite 与并发改密有极小 TOCTOU；令牌轮换、2FA/TOTP、Windows Hello、KMS 信封加密、完整 RBAC/邀请/配额、DPAPI 凭据托管与浏览器/命令隔离能力尚未落地。部署级 Provider 注册表由 `admin:write` 管理，尚无平台 owner 闸门/Provider 审计，当前只支持环境变量名引用密钥；本地 owner bootstrap 在设置密码后仍可经回环使用，CLI 尚未消费 `CHIRON_GATEWAY_LOCAL_BOOTSTRAP` 禁用它是已知配置缺口。团队部署时这些不得作为默认安全承诺。

## 11. 旧栈分批移除与清理

**当前状态**：旧 Electron/Vue/Go/Python/PageIndex/desktop-local/Alembic 代码仍在仓库；B1 仅完成两批失效文档引用清理，B2–B6 均未达到 §11.3 门禁，尚未删除。PRD 重写不改变这个事实。

### 11.1 原则

1. **替代在先，删除在后**：每批删除前，对应能力已由 Rust 实现并通过 parity 验收（旧功能对照表 + UI 集成/端到端 smoke）。
2. **按里程碑灰度切流**：旧 Go/Python 继续服务旧客户端，直到 Rust 网关/引擎按 `/v1/auth` → `/v1/sessions` → `/v1/agent` + `/v1/events` → `/v1/admin` 顺序接管；每步有反代回滚。
3. **每批独立提交/PR**：删除后 CI 全绿、`git grep` 无悬挂引用、契约不变或已同步更新；不得把功能改动/删除混为一批。
4. **不毁数据**：涉及用户数据的切换要求 canary 稳定 + 回滚演练后，才能删除旧实现。
5. **保留历史**：git 历史与备份 tag（如 `pre-gpui-kit-cleanup`）不动；旧设计稿清理，但 PRD/ADR/迁移/合规记录保留。
6. **桌面先、团队后**：Electron 随 Rust 桌面替代即删；Vue 仍承载团队 Web，必须等 `chiron-web` + Rust 网关接替团队模式后才能整体删（B3/B4 晚于 B2）。

### 11.2 依赖链

```text
Rust 桌面替代 Electron ─► 删 frontend-vue/electron + electron-builder + 桌面打包脚本
Rust Web/网关替代团队模式 ─► 删 frontend-vue/src（Vue）+ Go 网关 + Python 引擎（按模块）
PageIndex/文档管线 Rust 化 ─► 删 pageindex-service + Python sidecar 残留
```

旧 Vue SPA 由旧 Go 网关托管；删 Electron 不影响团队模式；删除整个 `frontend-vue` 必须等团队 Web 切到 `chiron-web` 后。

### 11.3 分批清单与门禁

| 批次（时机） | 删除内容 | 前置门禁（全部满足才可删） | 替代/保留 | 当前 |
| --- | --- | --- | --- | --- |
| **B0 骨架与卫生**（M1，随 PRD 批准） | 桌面占位 hello 常量/日志、过时 `GPUI_KIT` 1.0 版本串、无主无效注释、已完成事项的 `overhand` 条目、可再生成的审计摘要、已删文档残留引用 | PRD 批准；引用检查通过；不改变功能 | 更新交接文档指向本 PRD | 随 M1 收口 |
| **B1 旧栈注释/死代码卫生**（M1–M2，可并行、分批提交） | 旧 Electron/Vue/Go/Python 中判定可删的冗余整行注释、注释掉的代码、过时注释、已删 docs 引用；明确无引用的死文件/死导出/未使用模块 | 每批有等价 `--check`；对应语言构建/测试通过；`git grep` 无悬挂引用；旧栈功能仍在线 | 旧栈测试暂留至 B2–B6 随功能删除；工具指令、许可证头、docstring 与安全/并发说明保留 | 仅完成两批文档引用清理（见交接文档），其余未完成 |
| **B2 Electron 壳整体**（M2 末，Rust 桌面灰度稳定 + 回滚演练后） | 整个 `frontend-vue/electron/`（main/preload/supervisor/quick-ask/平台模块/测试）、`electron-builder.yml`、桌面打包 npm 脚本、相关 CI/模板/签名引用、`sandbox-service`（若已替代）、`desktop-local/`（由 store/安装器替代） | Rust 桌面可安装/自动更新/数据迁移真机通过；团队模式不依赖 Electron；Rust 平台能力 parity：单实例/托盘/快捷键/通知/Quick Ask/DPAPI/2FA/更新/本地栈管理 | `chiron-desktop`、`chiron-platform`、安装器 | **未满足，旧代码仍在** |
| **B3 Vue 页面按页**（M6–M7，团队 Web 灰度到 `chiron-web` 后逐页） | 对应 `frontend-vue/src/views/**`、`components/**`、`composables/**`、`stores/**`、路由条目、`api/**` 类型、旧 locales、`workers/**`、`styles/zcode-skin.css`、已迁移的前端质量脚本、旧 `public/` 静态资源 | 对应页面有 UI 集成/parity 验收；旧路由访问日志确认无流量；旧 Vue 仍由旧构建产物服务，不得随 B2 提前删源码 | `chiron-ui` 对应模块、`chiron-web` | **未满足** |
| **B4 Vue 整体与构建**（M6/M7） | 整个 `frontend-vue/`（src/public/scripts/index.html/vite/vitest/tsconfig/eslint/Dockerfile/nginx.conf/security-headers.conf/pnpm 锁/dist/release/node_modules） | `chiron-web` wasm 团队 Web 稳定 + 灰度 2 个版本 | `chiron-web`、静态托管 | **未满足** |
| **B5 Go 网关**（M5–M7，按路由切流） | `cmd/chiron*`（chiron、chiron-cli、chiron-acp、chiron-updater）、`internal/**` 相关包（api/auth/session/engine/db/storage/settings/market/im/agentgoal/kms 等）、`go.mod`/`go.sum`、Go 测试、Make 目标 | Rust 网关/引擎/客户端接管全部灰度路由并有回滚演练；`chiron-cli`/`chiron-acp` 已有 Rust 对应；更新链已由 Rust 替代 updater | `chiron-gateway`、`chiron-engine`、`chiron-cli`、`chiron-acp` | **未满足；`chiron-acp` 尚未建立** |
| **B6 Python 引擎与数据栈**（M4–M7，按模块） | `python-engine/app` 各模块（agent/tools/knowledge/memory/plugins/shadow/isolation/im/providers/queue 等）与测试、requirements/lock、venv 脚本；Alembic `migrations/`；Python 构建/安装脚本；`pageindex-service`；仅 Python/Node 用的 bundled 包；根 `vendor/` 未入库旧依赖残留；`.go-version`；旧 Docker/Compose | 对应模块 Rust parity；知识/PageIndex 迁移完成；团队 PG 数据迁移演练通过 | `chiron-engine`、`chiron-store`、Rust 文档管线 | **未满足** |
| **B7 文档/脚本/清理收尾**（M7，与各批并行） | 过时旧文档/旧发布脚本/Makefile 旧目标/旧 CI workflow（Go/Python/Vue/Electron 打包、已删 docs）；旧代码冗余整行注释；死代码（machete/udeps） | 每个删减点有引用检查与 CI 验证；B2–B6 已完成 | 精简后的 `scripts/`（§11.4） | **未到时机**；PRD 与 overhand 已重写，旧栈就绪盘点见 [报告](../reports/legacy-retirement-readiness.md)（B2–B6 全未达门禁，暂无可安全删除项） |

### 11.4 最终仓库形态（保留清单）

- `rust/`（全部现有 12 crate 与后续获批 crate）、`contracts/`、`assets/`、`licenses/`、`deploy/`（新安装器/签名/发布配置）、`.github/workflows/`（Rust CI、release、签名校验）、`docs/`（本 PRD、DSH 跟踪/ADR/迁移/合规）、`SECURITY.md`、`THIRD_PARTY_NOTICES.md`、`LICENSE`、`.gitignore`/`.gitleaks.toml`、`reports/` 中脱敏且仍有价值的验收/性能证据与索引（B7 清理临时/重复项）。
- 允许保留的少量脚本：Windows 代码签名与发布/校验脚本（最终可迁移 Rust xtask）、安装包验证、契约提取/检查（`scripts/extract_contracts.py`，M5 前保留，M7 可迁到 `chiron-contract` 子命令）、性能采集（`scripts/perf/`）。除此之外不保留 Go/Python/Node 业务代码。

### 11.5 注释与文档清理政策

- **清理对象**：复述代码的注释、被注释掉的代码、过时/误导注释、已删文档引用、无主 TODO（转 issue 或删除）、重复 changelog 式注释。
- **保留对象**：`///`/`//!` 公共 API 文档（`missing_docs`）、unsafe 安全理由、非显然的“为什么”、事务/锁/安全/性能约束、许可证头、工具指令（如 `//go:build`、`# type: ignore`，保留到对应旧文件被删）。
- **做法**：旧栈冗余注释在 B0/B1 用 `scripts/comment_cleanup.py` 的整行清单清理，并随 B2–B6 随代码删除；不再对已删代码二次扫描。Rust 以 `cargo clippy --workspace --all-targets -- -D warnings`、`cargo doc --no-deps` 零警告、公共项文档与评审检查为准；`scripts/comment_cleanup.py` 规则逐步迁移为 Rust lint/评审。
- **文档治理**：旧规划/设计稿已删；只保留本 PRD、[DSH 执行跟踪](dsh-visual-redesign.md)（执行期跟踪，收口后合并/归档）、[交接文档](overhand.md)（收尾后转历史或移除）、必要 ADR/迁移/合规说明；`reports/` 保留脱敏证据与索引，B7 清理临时/重复产物。每里程碑更新本 PRD/跟踪文档的状态与链接，**不新增重复的规划/changelog 文档**；PRD 不重复浏览器/基准报告的流水，只保留结论与门禁。

## 12. 里程碑与出口验收

> 假设 2–3 名 Rust 工程师；工期为估计，D-4 拍板后重估。**每个里程碑出口须同时满足**：对应功能 parity 表通过、性能门槛达标（§4）、测试/CI 绿（§13）、本批删除（§11）完成。未满足即不得宣称里程碑完成或删除下一批旧栈。

| 里程碑 | 交付 | 出口验收 | 删除批次 | 状态 |
| --- | --- | --- | --- | --- |
| **M0** | spike、crate 骨架、契约校验、注释审计与 CI 骨架 | 记录见 [M0 报告](../reports/m0-spike-report.md) | — | 已完成（历史） |
| **M1 基线与地基** | `gpui-kit =1.2.0`；gpui-pre/gpui-fast A/B；旧版性能基线脚本与报告；`chiron-ui` 设计系统+AppShell；`chiron-platform` Windows 基础；`chiron-desktop` 单进程骨架；IME/RTL/高 DPI 真机验收；i18n 管道 | 基线报告审核；设计系统 UI 集成/快照；平台单测+真机 smoke；冷启动 ≤1.5s 骨架验证 | B0；B1 并行 | 进行中，未出口（基线未冻结；真机验收未做） |
| **M2 核心对话闭环** | `chiron-store` SQLite/迁移/导入干跑；engine Provider/流式/工具循环/审批/压缩/预算/取消/恢复；gateway auth/session/agent/events/RBAC/SSE；client；Chat；`chiron-cli import-legacy` | Chat parity；流式/长转录/页面切换性能；本地 owner 登录→回合→审批→落库→断流恢复 E2E；secret/路径/SSRF 安全测试 | B1；Rust 桌面灰度稳定后 B2 | 进行中，未出口（核心切片有，parity/迁移/恢复未过） |
| **M3 工作台** | Dock 工作台；文件树/Editor（tree-sitter+LSP）/Diff/Git/搜索/预览；`chiron-term`；影子工作区、检查点/还原；SessionMap；富媒体 Popup | Workbench parity；大文件/大表/搜索性能；LSP 集成；真机键盘/IME | 无新批（B2 余项；B5/B6 待模块 parity） | 未开始（Workbench 仅只读第一切片） |
| **M4 知识与扩展** | Knowledge/PageIndex 客户端与 Rust 文档管线起步；Memory、Skills、Agents、Plugins/MCP、Market、Media、Notifications、Billing/Prices、Models/Providers、Profile/API Keys、Welcome/Onboarding、Admin 全套 | 各页 parity；Admin 权限/审计测试；图表/大表性能；知识/记忆迁移干跑 | B5/B6 模块级（灰度后）；Vue 页面留待 M6（B3） | 未出口（多数页面有第一切片，parity 未达） |
| **M5 团队服务与安全** | 团队 `chiron-server`（Postgres + 可选 Redis）；TLS/反代；多租户/RBAC/邀请/2FA/审计；配额/计费；IM 机器人；KMS/信封加密/轮换；`chiron-acp`；设备桥/浏览器自动化；安装器/签名/自动更新 | 团队 E2E 与负载测试；安全清单；安装/更新真机；灰度切流演练（auth→…）；迁移回滚演练 | B5（按路由）；B6（按模块） | 未开始 |
| **M6 Web wasm 与跨平台** | `chiron-web` 接 wasm 并打包/托管；团队 Web 全量切换；macOS/Linux 构建与基础；CI 矩阵 | Chrome/Edge/Firefox 浏览器 smoke；wasm 体积/性能；跨平台构建 | B3/B4（团队 Web 稳定 + 灰度 2 版本后）；B6 收尾 | 未出口（Chrome/Edge 已有第三波证据；Firefox/跨平台未验） |
| **M7 旧栈退役与发布** | 删除剩余旧栈；注释/死代码/文档清理；契约定稿；旧 vs Rust 性能报告；按 D-3 拍板发布（推荐 v2.0） | 全部删除批次完成；CI 绿；无残留引用；发布检查清单；回滚演练记录 | B5/B6 收尾、B7 全部 | 未开始 |

## 13. 测试、CI 与发布门禁

### 13.1 测试

- **单元/契约**：`cargo test --workspace`（后续评估 nextest）；contract 契约/版本；SSE 事件族与唯一终态/错误/审批；gateway 路由 oneshot 集成；存储迁移与作用域；`insta` 快照；`proptest` 边界。
- **UI 集成**：gpui-kit `#[gpui_kit::test]` + driver：真实组件、指针/键盘模拟、状态/焦点/布局/无障碍断言；Chat/Workbench/CommandPalette/审批等关键页覆盖；无头跑 CI。
- **端到端**：本地 mock LLM/测试服务覆盖回合/工具/审批/影子工作区；安装包后 `verify-after-build` 的 Rust/PS 版（端口/健康/登录/启动/卸载/升级）；旧数据导入干跑与回读校验。
- **性能**：`criterion`（夜间/发布前全量，PR 子集）、`chiron-bench`、`scripts/perf/` 端到端；基线对比与阈值回归门禁。
- **当前真实门禁**：`rust.yml` 已接 `fmt --check`、`clippy --all-targets -D warnings`、`cargo test --workspace`、`cargo doc --no-deps`（`RUSTDOCFLAGS=-D warnings`）、`chiron-web`/`chiron-client` 的 wasm32 check；`scripts/extract_contracts.py --check` 与 `scripts/check_ci_gates.py` 为迁移期检查，旧栈 CI 在对应栈删除前保留。UI driver、criterion/bench smoke、安装/签名/更新 job 尚未接线，按 M1/M2/M5 补齐。

### 13.2 CI 与供应链

- 目标 CI 矩阵：`rust.yml`（fmt/clippy/test/wasm、nextest、bench smoke）、Windows 安装/签名/更新验证 job、`cargo-deny`/`cargo-audit`、依赖缓存与 sccache。迁移期间旧 Go/Python/Vue CI 与 `check_ci_gates.py` 必须保留，直到 B4/B5/B6 对应栈删除并同步移除检查；不得为了“变绿”先删门禁。
- 契约提取/同步：更改 `contracts/` 或路由后更新 Rust 常量与契约测试；`contracts/` 是事实源，不从过期文档反推。
- 依赖治理：锁文件提交；新增/升级依赖须经 license/漏洞/未使用依赖检查；gpui-kit/gpui 升级须重跑 vendor 输入回归与性能对比。
- 每次里程碑出口附测试/CI 结果与性能报告；不得以“单元测试通过”替代真实浏览器/桌面/安装包验收。

### 13.3 发布

- Windows 安装器（NSIS 或自研，appId/更新通道按 D-3）、代码签名与验签、差异更新、发布说明与迁移指引、版本号策略（D-3）；替换旧更新链前并行验证签名/更新/回滚。
- 发布前：全部 §4 性能目标与 §12 里程碑出口；旧 vs Rust 对照报告；迁移干跑/回滚记录；B2–B6 对应删除门禁满足情况。未满足时不得发布“旧栈已退役”的版本叙述。
- 各里程碑/发布报告与证据使用相对链接入库；敏感信息脱敏。

## 14. 风险与缓解

| 风险 | 影响 | 缓解 |
| --- | --- | --- |
| 10× 口径与旧版基线偏差 | 目标可信度 | M1 首周冻结基线；按 ≥10× 相对改善重算阈值；报告透明拆分本地与上游 |
| gpui-kit 1.2/GPUI Fast 与 API 变化；vendor 输入补丁失效 | 返工/输入回归 | pin `=1.2.0`；A/B 保留 gpui-pre 回退；升级独立 PR；重跑 vendor/浏览器回归；跟踪 release notes 行为变更 |
| 富媒体缺口与 WebView2 覆盖限制 | 功能降级 | 原生优先；缺口统一独立 Popup；M4 评估 Rust 渲染；明确降级矩阵 |
| 终端/节点图/编辑器自研风险 | 工期 | M3 预留缓冲；核心终端（PTY/256 色/复制粘贴/查找）优先；节点图可降级列表 |
| 重写范围大、旧栈与旧 CI 仍在 | 延期/双维护 | 垂直切片 + 按里程碑灰度；非核心后置；D-4 收窄；每次只删已验证模块 |
| 数据迁移/兼容失败 | 用户数据风险 | 干跑、校验、回滚；旧库只读一版本；bcrypt/DPAPI/config 兼容测试；canary 2 版本 |
| Windows 真机 IME/RTL/托盘/快捷键/通知/多屏/高 DPI/Hello | 体验不达标 | M1 真机验收；gpui-kit IME/RTL 修复验证；失败记录并降级；不以单测替代 |
| 进程内直连绕过鉴权或回环暴露 | 安全 | capability/权限封装；仅回环 + 随机令牌；作用域过滤；安全测试；团队入口唯一 |
| wasm 限制（无 web-threads、无 WebView、体积/字体） | 团队 Web | `chiron-ui` 子集 + 降级矩阵；M6 spike/体积门禁；浏览器 smoke；不宣称桌面等价 |
| 构建/CI 成本；旧 CI 门禁被误删 | 开发效率/回归 | sccache/nextest/target 缓存；CI 分层（PR 快检/夜间全量）；门禁存在性检查保留到对应栈删除 |
| 发布链（签名/更新/安装）中断；许可证/字体/资产合规 | 发版/合规 | M2 起并行验证旧/新链；`cargo-deny`/审计；更新 `THIRD_PARTY_NOTICES.md`/`licenses/`；WebView2 分发条款确认 |

## 15. 待确认决策

| 编号 | 决策 | 推荐 | 备选与影响 | 当前 |
| --- | --- | --- | --- | --- |
| D-1 | 桌面本地存储 | SQLite 内嵌（单进程、启动/内存/包体达标）；团队 PostgreSQL | 内嵌 PG+Redis（兼容但多进程/慢/大，目标难达） | 已采用 SQLite 路径（当前 v14）；PostgreSQL 后端未完成 |
| D-2 | 渲染后端 | 先 `gpui-pre`（GPUI 0.3.0），M1 做 `gpui-fast`（0.1.25）A/B；≥10% 改善且稳定再切 | 直接 gpui-fast（风险高）；两者同 API，按 feature 切换 | 未完成 A/B，当前默认 gpui-pre |
| D-3 | 发布版本与身份 | 新主版本 v2.0（新 appId/更新通道；旧库导入） | 续用 `1.261229.x`（旧链融合复杂、升级语义模糊） | **已定并启动**：Windows 单机桌面生产版 `V2.270101.1`，直接切 main，项目自签证书固定信任，仅 GitHub Releases 更新，启动检查+用户确认并支持增量/差异更新；采用新数据根、不导入旧 Electron 数据、不强制 WinVerifyTrust；版本/新数据根/证书/NSIS/workflow/更新基础 P0+P1 已落地（[报告](../reports/production-release-update-p0-p1.md)）；桌面更新 UI/调用、delta 与真机安装待做 |
| D-4 | 首发功能范围 | 桌面：Chat + Workbench + 知识/记忆/技能/插件/Market + 模型/设置 + 基础管理；IM/高级管理/跨平台放后 | 一次性全量 parity（工期/风险集中） | **已定并启动**：仅 Windows 单机桌面；支持远程连接（cloud 模式+设备桥）与内置 cua-driver 用户授权（产品功能）；远程后端选定为**新建 Rust `chiron-server`**；其第一切片已实现（meta/client-config/init-admin；设备桥/CUA 仍 501，桌面 cloud 未接）；无需保留旧库；CUA 同意粒度/离线隔离等细节待确认 |
| D-5 | 团队 Web 过渡 | `chiron-web` wasm + Rust 网关接管团队模式后整体删旧 Vue；此前旧 Vue 由旧网关服务 | 长期保留旧 Vue（违背全栈 Rust、双维护） | 未拍板；旧 Vue 仍在线 |

## 附录 A：参考资料

- [DSH 全量视觉重构执行跟踪](dsh-visual-redesign.md)（§4.1 逐页能力/缺口、§5 验收门槛、§6 轮次）
- [交接文档](overhand.md)（环境、验证入口、当前未完成项）
- [DSH 真实 Chrome/Edge 验收报告](../reports/dsh-visual-e2e.md)（`f5699d3`；16/16 页、9/9 动作、已知缺陷与未覆盖项）
- [DSH 页面接线审计](../reports/dsh-page-wiring-audit.md)（第二波前基线，仅作历史对照）
- [M0 spike 报告](../reports/m0-spike-report.md)、[性能基线模板](../reports/perf-baseline-template.md)
- [gpui_platform_web 输入补丁说明](../rust/vendor/gpui_platform_web/PATCHES.md)、[输入修复浏览器回归](../reports/browser-e2e-input-fix.md)
- 契约与代码：`contracts/`、[rust/Cargo.toml](../rust/Cargo.toml)、[CI workflow](../.github/workflows/rust.yml)
- 合规：[SECURITY.md](../SECURITY.md)、[THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md)
- GPUI Kit：https://github.com/longbridge/gpui-kit 、https://gpui-kit.com 、https://docs.rs/gpui-kit

## 附录 B：性能测量口径（M1 落地为脚本）

| 指标 | 旧版测量 | 新版测量 |
| --- | --- | --- |
| 冷启动 | Electron 日志打点/外部计时：进程创建到主窗口可交互 | `chiron-desktop` `tracing` 打点（进程入口 → 窗口首帧可交互）+ 外部 PowerShell 计时 |
| 热启动 | 第二次启动到窗口可交互 | 新进程启动到首帧（同口径） |
| RSS/进程数 | 任务管理器/`Get-Counter` 统计整个旧进程树（Electron+Go+Python+PG+Redis+PageIndex） | `Get-Counter` 统计 `chiron-desktop` 及其子进程 |
| 安装包/安装/升级 | 安装器大小；PowerShell 计时 | 同口径 |
| 页面切换/滚动/流式帧 | Chrome DevTools Performance/rAF，P99 帧耗时 | gpui-kit 帧计时/`profiler` 或 `tracing`，P99 与掉帧数 |
| 大文件编辑/搜索/表格 | 旧前端实际编辑器/表格操作计时 | `chiron-bench` + UI 测试驱动操作计时 |
| 网关吞吐/延迟/扇出/连接 | 同机回环负载工具（`oha`/`wrk` 或 Rust loadgen）对 Go 网关 | 同一工具对 Rust 网关（桌面回环/团队） |
| 工具调度/流首字节 | 旧 Go→Python HTTP+JSON 往返/SSE 转发打点 | 进程内 channel 打点（mock LLM 零延迟） |
| 存储 P99 | 旧网关/Python 落库日志/DB 统计 | `chiron-store` 基准（SQLite WAL）与 tracing |

## 附录 C：旧页面/路由 parity 基线

- **页面**：`/`（Home）、`/chat`、`/welcome`、`/login`、`/invite/:token`、`/change-password`、`/models`、`/agents`、`/skills`、`/billing`、`/billing/prices`、`/profile`、`/api-keys`、`/media`、`/plugins`、`/knowledge`、`/knowledge/:id`、`/knowledge/settings`、`/market`、`/memory`、`/notifications`、`/share/:id`、`/s/:token`、`/schema-mismatch`、404。
- **管理后台**：`/admin` → monitor（overview/performance/queue/cache）、providers、users、audit、personas、settings、shares、datastores（redis/database）、diagnostics、service、knowledge、market、deps；历史重定向：dashboard、api-keys、performance、queue、cache、engine-env、redis、database。
- **桌面专属（无路由）**：Quick Ask 小窗、托盘/徽标、全局快捷键、通知、自动更新、本地栈管理、设备桥/浏览器自动化、Windows Hello/2FA、签名与验签流程。
- 每项的“已实现/未实现/限制”以 [DSH 执行跟踪](dsh-visual-redesign.md) §4.1 为准；本清单是 parity 对照基线，不是完成清单。
