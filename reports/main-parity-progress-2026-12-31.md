# main → gpui-kit 追平进度报告（2026-12-31 本轮）

> **口径**：旧侧 = `main` `614145f8a2`；Rust 侧 = `gpui-kit` HEAD `b40b285` + 当前工作树中相对 `6ea7b6e`
> 的未提交改动。旧合同冻结数不变：HTTP 522、Desktop IPC 65、静态工具 74、页面 38，合计 699。
>
> **方式**：只读源码/测试并更新 `contracts/parity/**`、`scripts/check_parity.py` 与本报告、台账报告。**未运行
cargo、未改业务代码、未 `git commit`**。因此下文“已真实落地”指**发现实现文件与测试代码并在产品调用链中接线**
> ，不是“本轮测试已执行通过”。测试执行结论需另行由持有 cargo 的 owner 给出。

## 0. 最新校验（Wave 2，2026-12-31 晚；当前状态，优先于本文件 §1–§5 的上一轮数字）

> 本节是台账当前最新状态；§1–§5 保留上一轮（Wave 1）的历史记录，其中“442/49/60/19 pending”“110 partial”等均为上一轮数字，不再代表当前台账。

- 校验：`python scripts/check_parity.py` → `Parity ledger: OK`；`python scripts/check_parity.py --fail-on-open` → 退出码 7（`OPEN ITEMS REMAIN (680)`，符合预期）。
- 当前状态：**19 done / 146 partial / 534 pending / 0 retired**；未关闭 = **680**，已关闭 = **19**。
- 相对上一轮（19 / 110 / 570 / 680）：**done ±0、partial +36、pending −36、未关闭 ±0**。36 条 `pending → partial`：HTTP 24、IPC 2、静态工具 5、页面 5；**本轮没有新增 done**。
- 分类：HTTP 522 = 16 / 88 / 418；Desktop IPC 65 = 0 / 18 / 47；静态工具 74 = 3 / 16 / 55；页面 38 = 0 / 24 / 14。
- 各工作包未关闭（partial + pending）不变：P0-1 113、P0-2 17、P0-3 7、P0-4 49、P0-5A 51、P0-5B 19、P1 367、P2 57。
- 增量条目、首条测试路径与“为什么仍是 partial”见 `reports/main-parity-ledger-2026-12-31.md` §5.5；已关闭的 19 条 done 未变化，完整清单见台账 §4（本文件 §2.1 仅记录 Wave 1 新增的 7 条 done）。
- 本轮只改 `contracts/parity/*.json` 与三份报告，未改 `scripts/`、业务源码；未运行 cargo、未 `git commit`。`.artifacts/round2-ui-lib.log` 的 570 passed / 2 failed（media_library 两条断言）是上一轮修改前日志，本轮未重跑确认，故不据此新增“测试已通过”声明。

## 1. Wave 1 计数变化（历史）

| 资产              | 上一版 done / partial / pending | 本轮 done / partial / pending | 未关闭（前 → 后）    |
|-----------------|------------------------------|-----------------------------|---------------|
| HTTP（522）       | 12 / 59 / 451                | **16 / 64 / 442**           | 510 → **506** |
| Desktop IPC（65） | 0 / 4 / 61                   | **0 / 16 / 49**             | 65 → **65**   |
| 静态工具（74）        | 0 / 6 / 68                   | **3 / 11 / 60**             | 74 → **71**   |
| 页面（38）          | 0 / 18 / 20                  | **0 / 19 / 19**             | 38 → **38**   |
| **合计（699）**     | 12 / 87 / 600                | **19 / 110 / 570**          | **687 → 680** |

- done（已关闭，等价）**12 → 19（+7）**；partial **87 → 110（+23）**；pending **600 → 570（−30）**；retired 仍为 0。
- 共 **31 条** item 状态发生变化：7 条升级 done、24 条升级 partial，均来自当前工作树证据；没有把 442+49+60+19 条 pending 挪动。

各工作包未关闭（partial + pending）：

| 工作包    | HTTP | IPC | 工具 | 页面 | 上轮合计 | 本轮合计    |
|--------|------|-----|----|----|------|---------|
| P0-1   | 42   | 0   | 71 | 0  | 116  | **113** |
| P0-2   | 16   | 0   | 0  | 1  | 17   | 17      |
| P0-3   | 4    | 3   | 0  | 0  | 7    | 7       |
| P0-4   | 47   | 0   | 0  | 2  | 49   | 49      |
| P0-5A  | 1    | 50  | 0  | 0  | 51   | 51      |
| P0-5B  | 6    | 10  | 0  | 3  | 23   | **19**  |
| P1     | 335  | 0   | 0  | 32 | 367  | 367     |
| P2     | 55   | 2   | 0  | 0  | 57   | 57      |
| **合计** | 506  | 65  | 71 | 38 | 687  | **680** |

Wave 1 校验输出（历史）：

```text
Parity ledger: OK
http-routes: items=522 unique_method_path=515 unique_url_endpoints=447 duplicate_url_endpoint_pairs=75
http-routes: items=522 done=16 partial=64 retired=0 pending=442 open=506
desktop-ipc: items=65 done=0 partial=16 retired=0 pending=49 open=65
tools: items=74 done=3 partial=11 retired=0 pending=60 open=71
pages: items=38 done=0 partial=19 retired=0 pending=19 open=38
TOTAL open=680 (closed = done + retired)
```

## 2. 本轮已真实落地（已写入台账）

### 2.1 升级为 done（7 条）

| 旧条目                        | Rust 实现                                                                                          | 测试证据                                                                                     | 说明                                                                      |
|----------------------------|--------------------------------------------------------------------------------------------------|------------------------------------------------------------------------------------------|-------------------------------------------------------------------------|
| `POST /v1/auth/login`      | `rust/crates/chiron-gateway/src/router.rs`（`create_password_only_login`）+ `two_factor.rs`        | `rust/crates/chiron-gateway/tests/two_factor.rs`                                         | 旧路径直接实现：口令 + 可选 TOTP/一次性恢复码；永不回退本地 owner 免密；2FA 限流/重放/恢复码/并发登录测试覆盖。     |
| `GET /v1/api-keys`         | `rust/crates/chiron-gateway/src/api_keys.rs` + `router.rs`                                       | `rust/crates/chiron-gateway/tests/api_keys.rs`、`api_key_tools_scope.rs`                  | 会话专用管理；列表/创建/审计；API Key 作为 Bearer 的只读/工具权限按 scope ∩ 角色收敛。               |
| `POST /v1/api-keys`        | 同上                                                                                               | 同上                                                                                       | 创建时仅返回一次明文，库内只存哈希/显示片段；会话专用（API Key 访问 403）；上限/名称/作用域校验与跨用户/租户隔离有测试。    |
| `DELETE /v1/api-keys/{id}` | 同上                                                                                               | 同上                                                                                       | 吊销立即生效，已吊销保留展示；用户删除/角色降级立即生效且不放大权限。                                     |
| `tool:shell/shell_exec`    | `rust/crates/chiron-engine/src/tools/shell.rs` + `tools/mod.rs`；`chiron-gateway/src/agent.rs` 装配 | `rust/crates/chiron-engine/tests/tools_runtime.rs`、`chiron-gateway/tests/agent_tools.rs` | 同名工具已注册进每回合 Agent；工作区 cwd、超时/取消、整棵进程树清理、输出上限、逐次审批；真实子进程与网关真 SSE 工具回合测试。 |
| `tool:git/git_status`      | `rust/crates/chiron-engine/src/tools/git.rs` + `workspace.rs`；gateway `agent.rs`                 | `tools_runtime.rs`、`agent_tools.rs`、`tests/workspace_tools.rs`                           | 同名只读工具，参数与旧工具一致（无参数）；只读、仓库边界/越界/非仓库顶层测试。                                |
| `tool:git/git_diff`        | 同上                                                                                               | 同上                                                                                       | 同名只读工具，保留 `staged` 参数；staged/unstaged、超大输出拒绝、仓库边界测试。                    |

注：4 条 HTTP done 属 P0-5B（登录 1 条原为 partial，API Key 3 条原为 pending）；3 条工具 done 属 P0-1。

### 2.2 已有真实实现、本轮升级为 partial（24 条）

| 范围            | 条目                                                                                                               | 已落地内容                                                                                                                                                                                            | 为什么不是 done                                                                                                           |
|---------------|------------------------------------------------------------------------------------------------------------------|--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|----------------------------------------------------------------------------------------------------------------------|
| HTTP ×1（P0-3） | `POST /v1/device-cua/`                                                                                           | 服务端 `POST /v1/devices/{id}/cua/list`、`/cua/call` 真实代理；桌面设备客户端执行本地 CUA + ConsentGate；服务端真 WS 假设备与桌面端测试                                                                                            | 旧公开路径与内部令牌形态未保留；同意在设备本地、服务端不可授予；仍单实例 hub。                                                                            |
| HTTP ×5（P1）   | `GET /v1/session-map/projects/{id}/files`、`files/search`、`files/search-content`、`file`、`diff`                    | `rust/crates/chiron-gateway/src/workspace.rs` 的 `/v1/workspace/tree                                                                                                                              | search                                                                                                               |file|git/diff`；鉴权/RBAC、根约束、越界/链接校验、数量上限；`tests/workspace.rs` + `tests/workspace_tools.rs` | 单根而非项目 id 作用域；无项目映射/分支/检查点/旧响应字段。 |
| IPC ×5（P0-5A） | `check-update`、`install-update`、`update-status`、`tray-unread`、`notify-native`                                    | `desktop/src/update_host.rs` 注入真实 `chiron-update` 服务（启动检查、确认后下载/校验/plan/安装）；`tray_host.rs` 真实托盘线程；`notifications.rs` + `notification_service.rs` 轮询并经 `platform::NativeNotifier` 投递；main 启动/停止接线 | 不是旧 renderer IPC channel；托盘/通知的 Windows 实际显示无自动化 E2E；真实 updater 替换/回滚未在本轮 E2E；页面现为原生 Settings 更新区。                   |
| IPC ×5（P0-5B） | `begin-two-factor`、`confirm-two-factor`、`disable-two-factor`、`get-two-factor-status`、`regenerate-recovery-codes` | gateway `two_factor.rs`（TOTP、加密存储、恢复码、重放/限流、local-owner 隔离）、client `two_factor.rs`、Profile/Login UI                                                                                              | 旧 Electron channel 由 HTTP + 原生 UI 替代；未保留 channel 形态与旧 Electron 安全语义。                                                 |
| IPC ×2（P0-3）  | `get-device-bridge-status`、`get-device-id`                                                                       | `desktop/src/device/{mod,client,identity}.rs`：按 audience 的 DPAPI Ed25519 身份、票据/WS/重连/撤销、BridgeStatus 快照；`device/tests.rs`、`real_server_tests.rs`                                                 | 仅后端/日志；Settings 尚无设备状态、设备 id 展示，也无旧 channel。                                                                         |
| 工具 ×5（P0-1）   | `web_fetch`、`run_in_background`、`job_output`、`job_kill`、`job_list`                                               | `tools/web.rs`（真实 HTTP GET，SSRF/私网/重定向/响应类型/大小/超时/取消）；`tools/jobs.rs`（真实后台子进程、会话隔离、输出、进程树终止、回合清理）；均已注册进 Agent                                                                                    | `web_fetch` 缺旧 `max_chars` 与 HTML→Markdown；jobs 旧实现用 Redis 跨回合/跨实例持久化，Rust 为每回合内存 JobManager，回合结束即清理、job_id 不能跨回合复用。 |
| 页面 ×1（P0-5B）  | `view:UserApiKeysView`                                                                                           | API Key 列表/创建（scope 选择、一次性明文/复制）/吊销确认在 `ui/pages/profile.rs` 真实接线，配套 client `api_keys.rs` 与页面测试                                                                                                  | 嵌在 Profile 内，不是旧独立顶层页面/路由，缺旧页面的独立说明与过期状态。                                                                            |

此外，以下既有 partial 条目的证据/备注也已刷新（状态不变）：`tool:fs_read/{read_file,ls,grep_files,search_files}`、
`tool:fs_write/{write_file,edit_file}`（补工作区搜索/写文件真实测试与注册证据，仍因旧参数/返回契约不同保持 partial）；HTTP
`GET /v1/plugins`（补 MCP server CRUD/健康/工具清单与 Agent `use_mcp` 审批链证据，旧安装/OAuth/allowlist 仍缺）；
`POST /v1/chat/submit`、`GET /v1/chat/sessions/{id}/messages`（补附件、核心工具、MCP、审批接线证据）；
`POST /v1/device-fs/ticket`、`GET /ws/device-fs`（补 fs/cua 数据面与桌面客户端证据）；`view:LoginView`、`view:ProfileView`（补
2FA 登录挑战、2FA/API Key 安全区证据）。

## 3. 仅后端 / 仅 UI / 部分：本轮落地的真实边界

### 3.1 已形成后端 + 客户端 + UI 的完整链路

- **用户 API Key**：`chiron-store/src/api_keys.rs`（schema v17 起）、`gateway/src/api_keys.rs`、`client/src/api_keys.rs`、
  `ui/pages/profile.rs`；路由鉴权与 RBAC 在 `gateway/src/router.rs` 接入；`chiron-gateway/tests/api_keys.rs`、
  `api_key_tools_scope.rs`、`chiron-client/tests/api_keys.rs`、Profile 页内联测试。
- **TOTP 2FA**：`store/src/two_factor.rs`、`gateway/src/two_factor.rs`、`client/src/two_factor.rs`、`ui/pages/profile.rs` +
  `login.rs`；TOTP/恢复码/禁用/重新生成路由与登录第二因素；`gateway/tests/two_factor.rs`（7 个集成测试）、
  `client/tests/two_factor.rs`、Profile/Login 内联测试。Windows Hello 仍未实现。
- **Workbench 搜索 / Git / 文件操作**：服务端 `gateway/src/{workspace.rs,router.rs}`（
  `/v1/workspace/{tree,file,directory,rename,delete,search,git/status,git/diff}`）、引擎
  `engine/src/{workspace.rs,tools/...}`、客户端 `client/src/workspace.rs`、UI `ui/pages/workbench.rs`（搜索/结果打开、Git
  状态/暂存切换/diff、新建文件/目录、重命名、删除确认）；测试覆盖 `gateway/tests/workspace.rs`、
  `engine/tests/workspace_tools.rs`、`client/tests/workspace.rs`、workbench 内联测试。
- **桌面更新宿主 + Settings 更新区**：`desktop/src/update_host.rs`、`desktop/src/main.rs`（启动检查 + 注入）、
  `ui/pages/settings.rs`（检查/准备/安装/进度/失败分类/最近结果）；测试 `update_host.rs`、`settings.rs`、`chiron-update`
  自身测试。
- **托盘与原生通知**：`desktop/src/tray_host.rs`（独立 OS 线程、隐藏窗口、图标/未读）、`desktop/src/notifications.rs`
  （轮询去重/基线/退避/文本清洗）、`desktop/src/notification_service.rs`、`desktop/src/main.rs` 启停；
  `platform/src/{tray.rs,notify.rs}` 与测试。
- **Admin 设备管理 UI**：`ui/pages/admin.rs` 新增 Devices 区块（服务端真实列表/撤销、确认、失败保留、刷新），client
  `devices.rs` + server 设备列表/撤销；测试 `admin.rs`。旧 13 个 Admin 命名路由中没有 Devices 页面，所以没有新增的旧页面条目被关闭。

### 3.2 仅后端 / 仅客户端协议，产品 UI 尚未接（因此相关旧条目仍不能 done）

- **Chat 附件**：`gateway/src/attachments.rs` + `router.rs`（`/v1/sessions/{id}/attachments`、附件项/内容；独立 512 KiB
  上限；消息/回合 `attachmentIds` 绑定）、`store/src/attachments.rs`（schema v16，元数据+磁盘文件）、
  `client/src/attachments.rs`、`gateway/tests/attachments.rs`（上传→消息→模型输入定界→历史回放；鉴权/RBAC/跨用户跨租户/大小类型/占用中消息/失败不绑定）。
  **没有发现 Chat 输入区/消息组件使用附件客户端方法的 UI 接线**，所以是后端 + 客户端协议 + 测试，不是用户可用的附件发送
  UI。旧契约没有同名附件路由，故没有直接改 HTTP 条目。
- **MCP**：`engine/src/mcp.rs`、`engine/src/mcp_tools.rs`（`use_mcp` 稳定代理、白名单/审批/错误脱敏/分页）、
  `gateway/src/mcp_plugins.rs` + `router.rs`（`/v1/plugins/mcp` CRUD、status/health/tools、per-user 工具偏好、Agent 回合按启用
  server 装配 `use_mcp` 并桥接 Chat 审批）、`store/src/mcp_plugins.rs`（schema v19）、`gateway/tests/mcp_plugins.rs`（6
  个集成测试）、`engine/tests/mcp_tools.rs`。**`ui/pages/plugins.rs` 仍明确写着 MCP/安装/OAuth 未实现，没有 MCP 配置 UI**
  ；因此旧 `GET /v1/plugins` 仍 partial，MCP 路径也不在旧契约中。
- **CUA 本地宿主 + 同意 + 驱动打包**：`engine/src/cua/{mod,driver,consent,audit,sha256}.rs`（清单/哈希/telemetry
  disable、tools/list 分页、ConsentGate、审计、停止回收）、`desktop/src/cua_consent.rs`（原生 Consent 对话框；参数值不外泄）、
  `desktop/src/device/cua.rs`（仅 opt-in 的真实 CUA executor）、`resources/cua-driver/**` 与
  `scripts/fetch-cua-driver.ps1`/`verify-cua-driver.ps1`/`verify-release-cua-driver.ps1`、
  `reports/cua-driver-packaging-2026-12-31.md`；测试 `engine/tests/cua.rs`（22）、`cua_real_driver.rs`（2）、`cua_manifest.rs`、
  `cua_job.rs`、`desktop/src/device/tests.rs`（真实驱动缺失时 fail-closed、超时、同意不绕过）。**CUA 目前是远程设备数据面的执行端
  **（服务端 `cua.list/cua.call` 代理；`features.cua_remote=true`），本地 Agent 注册表没有直接挂 CUA `use_capability`；需要
  `CHIRON_CUA=1`、可用驱动与桌面交互同意。旧 `tool:capability/use_capability` 仍 pending。
- **设备桥数据面**：`server/src/http.rs` + `device.rs` + `device_contract.rs`（
  `/v1/devices/{id}/fs/list|fs/read|cua/list|cua/call`，鉴权/所有权/404、请求大小/路径校验、hub 转发/超时/离线/错误映射）、
  `desktop/src/device/{mod,client,protocol,identity,fs,cua}.rs`（DPAPI 身份、票据、WS、心跳/重连、撤销、本地根文件只读、CUA
  同意）＋ `real_server_tests.rs`（真实进程内 server 端到端）；server `tests/device_bridge.rs` 16 个测试。**仍有单实例
  hub/tickets、旧帧不兼容、设备状态/设备 id 无 Settings UI、`get-device-settings` 仍 pending**。
- **API Key 管理 UI 在 Profile 内**：见 §2.2；没有独立 UserApiKeys 页面或路由。
- **工作区仍是部署级单根**：Workbench 真实搜索/Git/文件操作是可见 UI，但不对应旧 `session-map`
  的项目模型、检查点、历史/分支、隔离影子、终端、会话项目归属；这就是 P1 session-map 仍有 51 条 HTTP pending 的原因。

### 3.3 仅 UI/局部、仍需后端配套

- Login/Profile 的 2FA、API Key 区域依赖上述后端；登录页没有忘记密码、邀请、其他登录方式（旧
  `POST /v1/auth/{register,refresh,invite/accept}` 仍 pending）。
- Settings 更新区在没有桌面宿主注入时诚实显示“未接入更新服务”（`UpdateSettingsSource` 默认不可用）；网页/其他宿主不会获得真实更新能力。
- Admin Devices 区块只覆盖列表/撤销；设备设置、项目根授权、Hello、锁定/擦除等仍缺。

## 4. 仍未做（重点）

### 4.1 HTTP pending 442 条（按域）

| 域                   |  条数 | 代表缺口                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
|---------------------|----:|--------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| `/v1/admin`         | 165 | 除 Users/Audit/runtime settings 外的 Admin 运维面：监控/诊断/服务/数据存储/保留策略/队列/Redis/缓存/邮件/知识库配置/市场源/依赖/人格/份额/导出等                                                                                                                                                                                                                                                                                                                                                                                                                           |
| `/v1/session-map`   |  51 | 项目/工作区模型、检查点、git 分支/提交/stage/discard/PR/push、设备写回、影子隔离、时间线、会话归属；本轮只把 5 个只读文件路由映射为 partial                                                                                                                                                                                                                                                                                                                                                                                                                                      |
| `/v1/internal`      |  25 | Go↔Python 内部配置/DB/Redis/存储/审计/授权等旧内部接口                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `/v1/conversations` |  19 | 分支/重试/分叉/分享/计划/时间线/协作的旧对话形态                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                    |
| `/v1/im`            |  15 | IM 连接/飞书/微信绑定登录/资料/测试                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `/v1/memory`        |  13 | 自动抽取/摘要/冲突合并/画像/整理/搜索                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                          |
| `/v1/plugins`       |  12 | 插件安装/卸载/升级/OAuth/授权/allowlist/builtin/test（MCP 新路径已落地但旧插件生命周期仍缺）                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `/v1/kb`            |  11 | 解析/索引/重建/状态/统计/设置/可见性/删除文档                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `/v1/system`        |  11 | 组件/追踪/浏览器状态/系统指标/隔离配置等                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                         |
| `/v1/agent`         |  10 | 交互/回答/中断/steer/refine/output-controls/恢复等旧运行时形态                                                                                                                                                                                                                                                                                                                                                                                                                                                                                |
| `/v1/media`         |  10 | 文件夹/分片/完成/复制/批量删除/分享/签名/更新                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                     |
| `/v1/superagent`    |  10 | 超级代理设置/接管/状态/分段/中断                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `/v1/market`        |   8 | 来源/安装项管理/启停/卸载/条目详情                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                            |
| `/v1/sessions`      |   7 | 旧会话高级形态（其余域合计另列）                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                               |
| `/v1/subagent`      |   7 | 子代理运行/取消/重跑/steer/事件                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                           |
| `/v1/git`           |   6 | git 凭据 CRUD/可用性/轮转                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             |
| `/v1/skills`        |   6 | 安装/生成/发现/运行/注册/升级                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| `/v1/billing`       |   5 | 价格/路由建议/导出/回填                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                  |
| `/v1/checkpoints`   |   5 | diff/index/restore/preflight/索引补丁                                                                                                                                                                                                                                                                                                                                                                                                                                                                                              |
| 其他                  |  46 | `/v1/agents` 4、`/v1/uploads` 4、`/v1/auth` 3（register/refresh/invite/accept）、`/v1/jobs` 3、`/v1/traces` 3、`/v1/audio` 2、`/v1/capabilities` 2、`/v1/chat` 2（旧 chat/completions 等）、`/v1/onboarding` 2，以及 `/v1/activities`、`/v1/collab`、`/v1/commands`、`/v1/compositions`、`/v1/desktop`、`/v1/device-browser`、`/v1/knowledge`、`/v1/metrics`、`/v1/personas`、`/v1/quick-execute`、`/v1/search`、`/v1/share`、`/v1/shares`、`/v1/tools`、`/v1/usage`、`/v1/zcode-plugins` 各 1，以及根路径 `/docs`、`/media/s/{assetID}`、`/metrics`、`/ready`、`/search` |

### 4.2 Desktop IPC pending 49 条

- **BrowserView 16 条**：嵌入浏览器/标签页/导航/前进后退/刷新/边界/可见性/状态/网络策略全部未做。
- **桌面壳与系统集成**：`set-api-url`、`test-api-url`、`open-path`、`pick-directory`、`pick-document`、`project-roots`、
  `grant-project-root`、`revoke-project-root`、`relaunch-app`、`restart`、`restart-component`、`restart-local-backend`、
  `wipe-local-data`、`copy-text`、`get-app-info`、`get-os-account`、`get-hello-availability`、`verify-lock-password`
  、全局快捷键、Quick Ask、语音、外壳图形/内存、模型/引擎环境设置、挂载依赖等。
- **设备**：`get-device-settings` 仍 pending（没有用户可见的设备设置/根授权）；另有 P2 的 `voice-listen`、`voice-status`。
- IPC 的 done 仍为 0：Rust 桌面以原生页面/模块替代 Electron preload，不保留 channel 协议；旧能力即使有原生实现也只能按
  partial 记。

### 4.3 静态工具 pending 60 条

- `memory` 4、`skills` 5、`web/web_search` 1、`fs_read/{outline_file,glob_files,read_image,read_archive}` 4、
  `fs_write/{replace_in_files,delete_file}` 2、`shell/{execute_python,persistent_shell}` 2、`code_exec/run_code` 1、
  `git/{git_log,git_commit,git_branch}` 3、`delegation` 5、`browser` 11、`media` 7、`kb` 2、`pm` 4、`lsp` 2、`planning` 2、
  `capability` 2、`utilities` 3。
- 另有 11 条 partial 尚未等价：6 个文件工具（缺旧分页/追加/精确语义）、`web_fetch`（缺 max_chars/HTML→Markdown）、4
  个后台作业（缺跨回合/跨实例持久化）。**没有动态 MCP/CUA 工具被算进这 74 条**。

### 4.4 页面 pending 19 条

- 顶层 view 10 个：`WelcomeView`、`StartupCenterView`、`InviteAcceptView`、`ChangePasswordView`（Rust 仅有 Profile
  内改密，无独立流程）、`KnowledgeDetailView`、`KnowledgeSettingsView`、`PricesView`、`ShareView`、`SchemaMismatchView`、
  `NotFoundView`。
- Admin 命名路由 9 个：`AdminMonitor`、`AdminPersonas`、`AdminShares`、`AdminDataStores`、`AdminDiagnostics`、`AdminService`、
  `AdminKnowledgeConfig`、`AdminMarketSources`、`AdminDeps`。
- 19 条 partial 页面仍未等价：旧 Vue 的完整交互、加载/空/错误/边界状态、响应式布局与全部字段/动作未逐项验证（多数只在内联测试中验证状态机或局部渲染）。

### 4.5 其他跨域未关闭重点

- 团队/多租户：仍只有 SQLite 单实例；PostgreSQL、多副本设备 hub、邀请/配额、团队 Web 托管未做（本轮无相关 done）。
- 旧栈退场：没有新增退役条目；B2–B6 旧栈删除门禁未被本轮证据满足，`retired = 0`。
- 真实发布/更新：更新 UI 与宿主已接线，但没有本轮真实签名发布源上的端到端安装/回滚证据；不能把 Settings 更新区当作“自动更新已验收”。

## 5. Wave 1 台账校验与维护（历史）

- `python scripts/check_parity.py` → `Parity ledger: OK`，`TOTAL open=680 (closed = done + retired)`。
- 为识别真实测试文件中的 `#[tokio::test(flavor = "multi_thread", worker_threads = 2)]`，仅把 `scripts/check_parity.py` 的
  Rust 测试属性正则放宽为允许属性参数；校验强度（存在/非空/非测试目录/测试标记/安全相对路径）未变。
- 四个台账的 `rust_baseline` 已改为 HEAD `b40b285` + `worktree_in_flight_counted: true`，并在 note 中明确“工作树改动尚未
  commit，合并后需以提交内容复核”。
- 本轮未跑 cargo：所有“测试覆盖”均指测试路径存在且含测试标记；请由持 cargo 的 owner 在合并前执行对应包测试并复核 done 条目。
