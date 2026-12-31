# Chiron 与 main 的差距台账（overhand）

更新时间：2026-12-31 · 分支：`gpui-kit` · 当前版本：`2.270101.2`

本文件只保留接手必需的当前状态、**与 `main` 的差距**和下一波优先级。机器可校验的逐项台账在 [`contracts/parity/*.json`](../contracts/parity)，用 `python scripts/check_parity.py` 校验；环境、启动、门禁和架构见 [README](../README.md)。

> **结论：尚未追平 `main`，不能切换主分支。** 台账共 699 项，当前 **19 done / 146 partial / 534 pending**，按 `open = partial + pending` 计算仍有 **680 项未关闭**。`done` 要求与旧栈有真实等价实现和测试；后端已有但无客户端/UI、或 API 形状/语义仍不同的，只记为 `partial`。

## 1. 量化差距（2026-12-31 校验）

| 维度 | 旧栈条目 | done | partial | pending | open |
| --- | ---: | ---: | ---: | ---: | ---: |
| HTTP 路由 | 522 | 16 | 88 | 418 | 506 |
| Desktop IPC | 65 | 0 | 18 | 47 | 65 |
| Agent 工具 | 74 | 3 | 16 | 55 | 71 |
| 页面 | 38 | 0 | 24 | 14 | 38 |
| **合计** | **699** | **19** | **146** | **534** | **680** |

按工作包（open）：

| 工作包 | open | 主要构成 |
| --- | ---: | --- |
| P0-1 Agent 发动机 | 113 | HTTP 42、工具 71 |
| P0-2 MCP / CUA | 17 | HTTP 16、页面 1 |
| P0-3 设备桥 | 7 | HTTP 4、IPC 3 |
| P0-4 Chat / Workbench | 49 | HTTP 47、页面 2 |
| P0-5A 桌面壳 | 51 | IPC 50、HTTP 1 |
| P0-5B 安全 | 19 | IPC 10、HTTP 6、页面 3 |
| P1 产品面 | 367 | HTTP 335、页面 32 |
| P2 平台化 | 57 | HTTP 55、IPC 2 |

说明：这是**保守**口径，不含本轮之后可能新增的实现；`done` 仍只有 19 项，说明大量新功能只是接近旧契约或仅覆盖了部分能力，不能把“写完了后端/页面”直接当作 parity 关闭。

## 2. 当前主要缺口

### P0-1 Agent 发动机（open 113）

- 工具面：当前约 19 个静态工具；旧栈 74 个。缺 delegation/subagent（5）、memory 工具（4）、skills 工具（5）、`web_search`、知识库工具（2）、浏览器 11 工具、PM/LSP/planning/capability/utilities 等。
- 交互协议：缺 `/v1/agent/interactions*`、`answer` / `steer` / `interrupt` / `refine` / `recover`、`/v1/jobs*`、`sessions/{id}/{runtime,composition,subagents}` 等（HTTP 42 open）。
- 已有：文件/shell/Python/后台作业/`web_fetch`/Git 读写/待办、上下文预算与压缩、Profile 模型与工具白名单、MCP 适配、审批持久化与恢复。

### P0-2 MCP / CUA（open 17）

- 已有：stdio MCP 管理、工具发现/调用/审批、Plugins 页 MCP 区；真实 `cua-driver 0.73.7` 打包与固定 manifest 校验；本地 CUA 单次同意与预览脱敏。
- 缺：MCP HTTP/OAuth、安装/卸载/测试/批准/allowlist/authorization 生命周期、zcode-plugins 安装；本地 Agent 注册表未直接启用 CUA 工具；远程 CUA 完整策略与永久授权存储。

### P0-3 设备桥（open 7）

- 已有：服务端 fs/CUA 数据面、桌面设备客户端（DPAPI 身份、ticket/WS、心跳/重连/撤销）、设备管理与 Settings 状态；默认关闭（`CHIRON_DEVICE_FS=1` / `CHIRON_CUA=1`）。
- 缺：多根目录授权 UI、`fs.stat/hash/walk/write`、远程 CUA 完整同意链、项目能力路由；ticket/hub 仍是单实例内存态，未做多副本。

### P0-4 Chat / Workbench（open 49）

- 已有：附件后端/客户端/UI、审批恢复后端、工作区搜索与 Git 状态/diff、文件新建/重命名/删除、Git 写工具。
- 缺：审批恢复 UI、附件图片 vision 通路、终端、检查点/还原、SessionMap；conversations 分支/fork/rewind/plan/share、`chat/completions`、分片上传等（HTTP 47 open）。

### P0-5A 桌面壳（open 51）

- 已有：更新检查/下载/校验/回滚宿主、托盘与原生通知、全局热键、Quick Ask、应用图标、单实例、设备状态。
- 缺：BrowserView 16 个 IPC（嵌入浏览器/标签/导航/网络策略）；`pick-directory` / `pick-document` / `open-path`；项目根授权；`relaunch` / `restart` / `wipe`；全局快捷键 setter；语音；Windows Hello UI；本地栈启动/修复/清数据。

### P0-5B 安全（open 19）

- 已有：API Key（哈希存储、scope∩角色、吊销）、TOTP 2FA 与恢复码、`local_bootstrap` 开关、设备状态、跨实例之外的基础限流、MCP 审批加固、路径/硬链接/Git filter 安全修复。
- 缺：Windows Hello 接入登录/锁屏/验证；会话/设备管理；API key 轮换/过期/管理端；跨实例限流；KMS；`register` / `refresh` / `invite` / `accept` 路由与 InviteAccept/ChangePassword 页面。

### P1 产品面（open 367）

- 媒体库：后端+客户端+UI 已真实接线（文件夹/标签/移动/复制/属性/下载/分享/撤销/过期）；缩略图当前诚实返回 501，未生成。
- Memory：自动抽取/候选审核/整理/导入导出/保留清理**仅后端**；无 UI、无向量、无 Agent 自动注入。
- 知识库：文档分块摄取、FTS/LIKE/hybrid 检索与 UI；无 PDF/Office 解析、向量/embedding、LLM 抽取、KB 级 build/reindex/status/settings/stats/visibility/share。
- Admin：Users/Audit/Settings/Devices 已接入；系统状态/诊断/监控/服务**仅后端**，无 Monitor/Diagnostics 面板；缺 database configs/query/optimize、Redis、queue、storage、mail、retention、billing、deps 等大量旧路由。
- 其他：InviteAccept、独立 ChangePassword、Prices、Share、SessionMap（51 项：项目模型/checkpoints/git 写/PR/push/shadows）、Market/Plugins/Agents/Skills 仍浅、Billing 只有 usage。

### P2 平台化（open 57）

PostgreSQL、真实多租户/团队 Web、IM、superagent、ACP、多副本设备桥、旧栈 B2–B6 退役均未完成。

## 3. 本轮已真实落地（未提交前请以提交历史为准）

- 媒体库完整管理后端/客户端/UI；显式 `parentId: null` 移动到根目录修复。
- Memory 自动化后端与测试（规则抽取、去重、审核、整理、导入导出、保留清理、来源快照）。
- Admin 系统状态/诊断/监控/服务后端（无 UI）。
- Settings 的 `local_bootstrap` 真实开关、设备/CUA 状态区。
- 知识库分块摄取/检索客户端/UI；MCP 插件配置客户端/UI；Chat 附件 UI；Git 写工具与只读历史。
- 审批恢复与并发修复；硬链接/别名/Git worktree filter 安全修复；媒体旧 blob 安全替换；Unix PGID 防复用；CUA 预览脱敏。
- 设备桥服务端/桌面客户端/管理 UI；真实 CUA 驱动打包、握手、同意与 Windows Hello 平台 helper。
- 更新宿主、托盘/通知、热键/Quick Ask、应用图标、Welcome/StartupCenter/404/SchemaMismatch。

## 4. 验证与发布状态

- 当前发布提交：`a94f5a7`（`chore(release): 2.270101.2`），tag `V2.270101.2` 已推送。
- 全量 `cargo test --workspace --no-fail-fast --locked`：**2238 passed / 0 failed / 19 ignored（137 个测试结果套件）**。
- `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`RUSTDOCFLAGS=-D warnings cargo doc --workspace --no-deps`、`cargo check -p chiron-web -p chiron-client --target wasm32-unknown-unknown`：均已在本次发布代码上通过。
- 公开发布为 `V2.270101.2`（Windows x64），tag 指向 `a94f5a7`；已完成构建、签名、静默安装、增量更新与完整包回退验证。发布证据见 [reports/release-v2.270101.2.md](../reports/release-v2.270101.2.md)。

## 5. 下一波优先级

1. **Admin 运维 UI**：把已有 `/v1/admin/system`、`/diagnostics(/summary)`、`/monitor/overview`、`/service`、`/database/status` 接成真实面板（先不造假图表/假数据）。
2. **Memory 自动化 UI**：候选审核、整理、导入导出、保留清理；再接 Agent memory 工具与自动注入。
3. **Chat 审批恢复 UI**：待处理/已过期审批、恢复/拒绝与状态展示。
4. **P0-1 工具补齐**：delegation/subagent、`web_search`、memory/skills/KB 工具；随后交互协议与 jobs/runtime 路由。
5. **认证闭环**：register/refresh/invite/accept、InviteAccept/ChangePassword、Windows Hello 接入。
6. **BrowserView 16 IPC** 与桌面项目根授权、`pick-*`/`open-path`/`relaunch`/`wipe`。
7. **插件生命周期/OAuth**、SessionMap、知识库 PDF/Office/向量。
8. **P2**：PostgreSQL、多租户/团队 Web、IM/superagent/ACP、多副本设备桥、旧栈退役。

## 6. 交接注意

- 每个“done/partial”必须有真实实现与测试路径；台账改动后运行 `python scripts/check_parity.py`，不要用后端已实现替代用户可用。
- 不要并发跑多个 Cargo；本机 31GB 内存，`-j 2`、`CARGO_INCREMENTAL=0`，构建/测试由主线程串行。
- 真实 CUA 必须 opt-in 且有可见交互桌面；`resources/cua-driver` 的 manifest/逐文件哈希不符即 fail-closed。
- 自签发布证书私钥在仓库外，固定指纹见 `rust/crates/chiron-update/trust/`；更新清单 `min_updater_version` 必须保持 `2.270101.1`。
- 当前差距约 680/699 项未关闭；按本轮吞吐估算，完整追平并超越 `main` 至少还需数周（稳妥 1–3 个月），P0 核心面约 2–4 周。不要把“骨架完成”表述成“已追平”。
