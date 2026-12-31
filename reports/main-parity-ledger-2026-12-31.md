# main → gpui-kit 追平台账（P0-0 parity 控制面，2026-12-31；工作树证据更新）

> **目的**：把“追平 main”从口号变成一份可机器校验、可逐条追踪、不能伪造 done 的合同台账。
>
> **冻结口径**：旧侧 = `main` `614145f8a2`（2026-12-29）；Rust 侧 = `gpui-kit` HEAD `6694c8e`，并**计入当前工作树中 11 个已修改文件的未提交修复**。工作树改动尚未 commit；合并到主线后须以提交内容复核。
>
> **Wave 2 更新（2026-12-31 晚）**：在上一版（基线 b40b285 / 6ea7b6e）基础上，按 6694c8e 与当前工作树重新审计；只更新 `contracts/parity/*.json`（status/disposition/rust_counterpart/implementation/tests/notes 与派生 counts）及本报告、进度报告、差距报告时效说明。未改 `scripts/`、业务源码或其他 contracts/docs；未运行 cargo/build/test、未 `git commit`。

## 0. 摘要

- 四类冻结源合计 **699** 条：522 条旧 HTTP 路由 + 65 个 Desktop IPC + 74 个静态工具 + 38 个页面路由（25 个顶层 Vue view + 13 个 Admin 命名路由）。
- 状态：**19 done（等价）**、**146 partial（替代/部分）**、**534 pending（未做）**、**0 retired**；未关闭（partial + pending）= **680**，已关闭（done + retired）= **19**。
- 与上一版台账（19 / 110 / 570 / 680）相比：**done ±0、partial +36、pending −36、未关闭 ±0**。36 条 `pending → partial`（HTTP 24、IPC 2、工具 5、页面 5）本轮计入；**没有新增 done**：新媒体库、Memory 自动化、Admin 系统只读面、知识摄取、Git 写工具、设备状态 UI 等在路径/参数/返回/工具契约或页面路由上与旧合同不同，或仅后端/仅平台 helper。
- HTTP：522 条 = 16 done + 88 partial + 418 pending；**515 是旧注册键 `(method, mount, path)` 的唯一数**。按最终 URL `(method, path)` 去重只有 **447** 个唯一端点（75 对通过 mount 与显式注册重复）。详见 §1.1。
- IPC 65：0 done / 18 partial / 47 pending；Tools 74：3 done / 16 partial / 55 pending；Pages 38：0 done / 24 partial / 14 pending。
- **没有把“只有库/只有 README/只有单测/只有页面模块但未接入”的条目写成 done。** 媒体库（文件夹/标签/移动/复制/分享/属性/下载/缩略图 501）、Memory 自动化后端（无 UI/无向量）、Admin 系统状态/诊断/监控/服务只读、Settings local_bootstrap 真实开关、知识库摄取/分块/检索、MCP 配置客户端+UI、Git 写工具、审批恢复持久化、设备桥状态页、CUA 驱动/同意、2FA/API Key UI、Welcome/StartupCenter/404/SchemaMismatch 等，已写入 `partial` 的证据/备注或 `pending` 的现状备注，但没有据此虚报等价。
- 校验：`python scripts/check_parity.py` → `Parity ledger: OK`，`TOTAL open=680`；`python scripts/check_parity.py --fail-on-open` → 退出码 7（`OPEN ITEMS REMAIN (680)`，符合预期）。本轮未运行 cargo/build/test；`.artifacts` 中最近可读的 `round2-ui-lib.log` 为 570 passed / 2 failed（两条 `media_library` 断言，之后有未提交修改但本轮未重跑确认），故仅登记“测试代码存在”，不新增“测试已通过”声明。


## 1. 冻结基线

| 资产 | 旧源（main） | 冻结数量 | 说明 |
| --- | --- | ---: | --- |
| HTTP 路由 | `contracts/http-routes.json`（main 的 Go 路由提取物，未改） | 522 条 | 515 个唯一 `(method, mount, path)` 注册；447 个唯一最终 URL；75 对同 URL 重复注册 |
| Desktop IPC | `contracts/desktop-ipc.json`（main 的 preload 提取物，未改） | 65 个 channel | 37 个 `invoke` + 28 个 channel-only（`method: null`） |
| 静态工具 | `main:python-engine/app/tools/groups.py` → `contracts/parity/sources/tools.json` | 18 组 / 74 个工具名 | 组与工具逐条冻结；动态 MCP/插件/CUA 工具另计，不在本表 |
| 页面 | `main:frontend-vue/src/views/*.vue` 顶层 + `main:frontend-vue/src/router/index.ts` → `contracts/parity/sources/pages.json` | 25 个顶层 Vue view + 13 个 Admin 命名路由 | 25 个 view 全部来自 main 顶层 `.vue`；13 个 Admin 命名路由全部来自 main router |

- HTTP/IPC 的冻结源就是既有 contracts（本交付未修改）。校验脚本每次从这两份源重新推导 id，与台账逐条比对；任何增删都会使检查失败。
- tools/pages 在 main 中没有独立机器契约，源提取为 `contracts/parity/sources/{tools,pages}.json`，台账 id 集合与快照严格一致。
- 冻结提交（供审计）：`main = 614145f8a201e6e72259e595388f1050b86741092660707f6e59ff98dbf25d83`；
  `gpui-kit HEAD = 6694c8eef70e7cf49f01fb4942eefe6930d53106e02d36b4dfbb63a05436c292`；上一版 Rust 基线 =
  `b40b285f2711222742f6e2735bf688e9a7389a0b743b8b987972524a882bb469`（Wave 1）/ `6ea7b6e7eb84f094aa67fafed0d9d96652914de74cd7207340dabffa9e55a8e0`。

### 1.1 515 与 447：HTTP 唯一数的真实口径

- **522** 行源记录（台账逐条保留 522 个 item）。
- 按唯一注册键 `(method, mount, path)` 去重 = **515**（源里 7 对完全相同的注册键来自 mount 路由与显式路由并存）。这是“515”的口径。
- 按最终 URL `(method, path)` 去重 = **447**。有 **75** 个 URL 同时存在 mount 注册和显式注册（其中 68 对是 `/v1/admin` 的
  mount 路由被显式再注册），因此 522 行只对应 447 个不同 URL。
- 台账 `counts.unique_method_path = 515` 沿用报告口径，同时显式写入 `counts.unique_url_endpoints = 447` 与
  `counts.duplicate_url_endpoint_pairs = 75`，并在 `count_basis` 写明定义。校验脚本断言 522/515/447/75。

### 1.2 证据口径：工作树本轮已计入，但仍不按“文件存在”升级

- `done/partial` 的实现与测试路径必须真实存在于当前仓库、非空；测试路径要么在 `tests/` 下，要么文件内含可见的 Rust
  测试属性（含带参数的 `#[tokio::test(flavor = ...)]`）。
- 本轮把工作树中相对 `6ea7b6e` 新增的实现/测试计入 `done`/`partial`，因为任务明确要求记录这些已落地的改动；但只升级能在文件中指出真实实现、真实测试与产品调用链的条目。
- 旧契约条目的**路径/方法/参数/返回/持久化语义/页面路由**仍按旧合同判定，不以“同名模块存在”替代。例如新增的 MCP
  插件管理、附件、CUA、设备数据面、Workbench 搜索/Git 很多没有旧契约中的同名路径，只能映射到最接近的旧条目并标 partial，或保留
  pending。
- `tests` 中内联测试（页面模块、`tools/web.rs`、`notifications.rs`、`update_host.rs`、`device/tests.rs`
  等）视为验收证据；这只证明测试代码存在，不等于本轮已执行，也不等于行为逐字段等价。

## 2. 四态定义与判定规则

| status    | disposition   | 含义                                        | 台账要求                                                                                          |
|-----------|---------------|-------------------------------------------|-----------------------------------------------------------------------------------------------|
| `done`    | `equivalent`  | 旧合同条目由 Rust 等价承接，且产品调用链与验收测试真实存在          | `implementation` 与 `tests` 非空；路径存在/非空；实现不是 tests/docs；测试路径有 test 标记；`rust_counterpart` 指向对应实现 |
| `partial` | `alternative` | 已有真实实现与测试，但只能是替代路径、不同方法/参数/返回形态，或仍有明确能力缺口 | 与 `done` 同样的证据要求；仍计入未关闭                                                                       |
| `retired` | `retired`     | 产品已书面决定不再提供该旧能力/旧形态                       | `retirement.product_decision`、`decided_by`、`decided_at`、`evidence` 四项非空                       |
| `pending` | `pending`     | 未做（默认）；没有真实等价实现与验收测试                      | `implementation`/`tests` 为空，`notes` 必须说明未做                                                    |

- `pending` 不能因为“库里已有模块”改成 done；只能由产品调用链 + 测试证据升级。
- `retired` 不是“先不做”的同义词；本轮没有新增可由产品 owner 引用的退役决定，因此 **retired = 0**。
- `partial` 不是小型 done：任何未关闭项都会在脚本输出中按工作包计数；`--fail-on-open` 可把未关闭数变成门禁失败（退出码 7）。

## 3. 汇总计数

| 资产                         | 冻结条目    | done   | partial | retired | pending | 未关闭（partial+pending） |
|----------------------------|---------|--------|---------|---------|---------|----------------------|
| HTTP                       | 522     | 16     | 88      | 0       | 418     | 506                  |
| Desktop IPC                | 65      | 0      | 18      | 0       | 47      | 65                   |
| 静态工具                       | 74      | 3      | 16      | 0       | 55      | 71                   |
| 页面（view + Admin 命名路由，共 38） | 38      | 0      | 24      | 0       | 14      | 38                   |
| **合计**                     | **699** | **19** | **146** | **0**   | **534** | **680**              |


### 3.1 各工作包未关闭数量（脚本逐次输出）

| 工作包   | HTTP | Desktop IPC | 静态工具 | 页面 | 未关闭合计 |
|-------|------|-------------|------|----|-------|
| P0-1  | 42   | 0           | 71   | 0  | 113   |
| P0-2  | 16   | 0           | 0    | 1  | 17    |
| P0-3  | 4    | 3           | 0    | 0  | 7     |
| P0-4  | 47   | 0           | 0    | 2  | 49    |
| P0-5A | 1    | 50          | 0    | 0  | 51    |
| P0-5B | 6    | 10          | 0    | 3  | 19    |
| P1    | 335  | 0           | 0    | 32 | 367   |
| P2    | 55   | 2           | 0    | 0  | 57    |

> 表中数字是 **未关闭**（partial + pending），不是该工作包的总条目数；`done`/`retired` 不计入。本轮没有新增 done，因此各工作包未关闭合计与上一版相同；`partial`/`pending` 构成变化为 HTTP 64→88 / 442→418、IPC 16→18 / 49→47、工具 11→16 / 60→55、页面 19→24 / 19→14。
>
>
> 本轮脚本输出：

```text
Parity ledger: OK
http-routes: items=522 unique_method_path=515 unique_url_endpoints=447 duplicate_url_endpoint_pairs=75 (counts verified from contracts/http-routes.json)
http-routes: items=522 done=16 partial=88 retired=0 pending=418 open=506
desktop-ipc: items=65 done=0 partial=18 retired=0 pending=47 open=65
tools: items=74 done=3 partial=16 retired=0 pending=55 open=71
pages: items=38 done=0 partial=24 retired=0 pending=14 open=38
TOTAL open=680 (closed = done + retired)
```

`python scripts/check_parity.py --fail-on-open` → 退出码 7（`Parity ledger: OPEN ITEMS REMAIN (680)`，符合预期）。

## 4. 已实现（done / 等价）清单

共 **19** 条 done：HTTP 16、静态工具 3，IPC 与页面 0。每条均可在 JSON 中看到完整 `implementation`/`tests`/`notes`。本轮（Wave 2）无新增 done；36 条新增 partial 见 §5.5。

### 4.1 HTTP done（16 条）

| 旧条目 id                                                               | Rust 等价路由                     | 工作包   | 实现路径                                                                                     | 验收测试路径                                                                                                  |
|----------------------------------------------------------------------|-------------------------------|-------|------------------------------------------------------------------------------------------|---------------------------------------------------------------------------------------------------------|
| http:GET:/v1/admin/users@internal/api/admin.go:56                    | GET /v1/admin/users           | P1    | rust/crates/chiron-gateway/src/admin.rs                                                  | rust/crates/chiron-gateway/tests/admin.rs                                                               |
| http:GET:/v1/admin/users@internal/api/routes_admin.go:43             | GET /v1/admin/users           | P1    | rust/crates/chiron-gateway/src/admin.rs                                                  | rust/crates/chiron-gateway/tests/admin.rs                                                               |
| http:GET:/v1/agents@internal/api/gateway_router.go:440               | GET /v1/agents                | P0-1  | rust/crates/chiron-gateway/src/agents.rs                                                 | rust/crates/chiron-gateway/tests/agents.rs                                                              |
| http:POST:/v1/agents@internal/api/gateway_router.go:441              | POST /v1/agents               | P0-1  | rust/crates/chiron-gateway/src/agents.rs                                                 | rust/crates/chiron-gateway/tests/agents.rs                                                              |
| http:DELETE:/v1/agents/{id}@internal/api/gateway_router.go:444       | DELETE /v1/agents/{id}        | P0-1  | rust/crates/chiron-gateway/src/agents.rs                                                 | rust/crates/chiron-gateway/tests/agents.rs                                                              |
| http:GET:/v1/agents/{id}@internal/api/gateway_router.go:442          | GET /v1/agents/{id}           | P0-1  | rust/crates/chiron-gateway/src/agents.rs                                                 | rust/crates/chiron-gateway/tests/agents.rs                                                              |
| http:GET:/v1/api-keys@internal/api/api_keys_handler.go:173           | GET /v1/api-keys              | P0-5B | rust/crates/chiron-gateway/src/api_keys.rs<br>rust/crates/chiron-gateway/src/router.rs   | rust/crates/chiron-gateway/tests/api_keys.rs<br>rust/crates/chiron-gateway/tests/api_key_tools_scope.rs |
| http:POST:/v1/api-keys@internal/api/api_keys_handler.go:174          | POST /v1/api-keys             | P0-5B | rust/crates/chiron-gateway/src/api_keys.rs<br>rust/crates/chiron-gateway/src/router.rs   | rust/crates/chiron-gateway/tests/api_keys.rs<br>rust/crates/chiron-gateway/tests/api_key_tools_scope.rs |
| http:DELETE:/v1/api-keys/{id}@internal/api/api_keys_handler.go:175   | DELETE /v1/api-keys/{id}      | P0-5B | rust/crates/chiron-gateway/src/api_keys.rs<br>rust/crates/chiron-gateway/src/router.rs   | rust/crates/chiron-gateway/tests/api_keys.rs<br>rust/crates/chiron-gateway/tests/api_key_tools_scope.rs |
| http:POST:/v1/auth/login@internal/api/routes_auth.go:14              | POST /v1/auth/login           | P0-5B | rust/crates/chiron-gateway/src/router.rs<br>rust/crates/chiron-gateway/src/two_factor.rs | rust/crates/chiron-gateway/tests/two_factor.rs                                                          |
| http:POST:/v1/auth/password@internal/api/routes_auth.go:37           | POST /v1/auth/password        | P0-5B | rust/crates/chiron-gateway/src/auth.rs                                                   | rust/crates/chiron-gateway/tests/profile.rs                                                             |
| http:GET:/v1/auth/session@internal/api/routes_auth.go:25             | GET /v1/auth/session          | P0-5B | rust/crates/chiron-gateway/src/auth.rs                                                   | rust/crates/chiron-gateway/tests/gateway.rs                                                             |
| http:DELETE:/v1/media/{id}@internal/api/routes_media.go:31           | DELETE /v1/media/{id}         | P1    | rust/crates/chiron-gateway/src/media.rs                                                  | rust/crates/chiron-gateway/tests/media.rs                                                               |
| http:GET:/v1/models@internal/api/gateway_router.go:334               | GET /v1/models                | P1    | rust/crates/chiron-gateway/src/models.rs                                                 | rust/crates/chiron-gateway/tests/models.rs                                                              |
| http:GET:/v1/notifications@internal/api/notifications.go:368         | GET /v1/notifications         | P1    | rust/crates/chiron-gateway/src/notifications.rs                                          | rust/crates/chiron-gateway/tests/notifications.rs                                                       |
| http:DELETE:/v1/notifications/{id}@internal/api/notifications.go:371 | DELETE /v1/notifications/{id} | P1    | rust/crates/chiron-gateway/src/notifications.rs                                          | rust/crates/chiron-gateway/tests/notifications.rs                                                       |

- `POST /v1/auth/login`：旧路径直接实现（口令 + 可选 TOTP/恢复码，永不回退本地免密）；`tests/two_factor.rs` 的别名登录与本地
  owner 隔离测试覆盖。
- API Key 三条：旧路径直接实现（会话专用管理、创建时仅一次明文、库内存摘要、吊销/列表/范围收敛/审计/跨租户隔离）；证据为
  `tests/api_keys.rs`、`tests/api_key_tools_scope.rs`。
- 其余 12 条为上一版既有 done（auth/session、改密、模型目录、Admin Users、Agents CRUD、应用内通知、媒体删除）。

### 4.2 静态工具 done（3 条）

| 旧条目 id                | Rust 同名工具                                           | 工作包  | 实现路径                                                                                                                                                                              | 验收测试路径                                                                                                                                                    |
|-----------------------|-----------------------------------------------------|------|-----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|-----------------------------------------------------------------------------------------------------------------------------------------------------------|
| tool:shell/shell_exec | engine shell_exec tool（tools::shell::ShellExecTool） | P0-1 | rust/crates/chiron-engine/src/tools/shell.rs<br>rust/crates/chiron-engine/src/tools/mod.rs<br>rust/crates/chiron-gateway/src/agent.rs                                             | rust/crates/chiron-engine/tests/tools_runtime.rs<br>rust/crates/chiron-gateway/tests/agent_tools.rs                                                       |
| tool:git/git_status   | engine git_status tool（tools::git::GitStatusTool）   | P0-1 | rust/crates/chiron-engine/src/tools/git.rs<br>rust/crates/chiron-engine/src/tools/mod.rs<br>rust/crates/chiron-gateway/src/agent.rs<br>rust/crates/chiron-engine/src/workspace.rs | rust/crates/chiron-engine/tests/tools_runtime.rs<br>rust/crates/chiron-gateway/tests/agent_tools.rs<br>rust/crates/chiron-engine/tests/workspace_tools.rs |
| tool:git/git_diff     | engine git_diff tool（tools::git::GitDiffTool）       | P0-1 | rust/crates/chiron-engine/src/tools/git.rs<br>rust/crates/chiron-engine/src/tools/mod.rs<br>rust/crates/chiron-gateway/src/agent.rs<br>rust/crates/chiron-engine/src/workspace.rs | rust/crates/chiron-engine/tests/tools_runtime.rs<br>rust/crates/chiron-gateway/tests/agent_tools.rs<br>rust/crates/chiron-engine/tests/workspace_tools.rs |

- `shell_exec`、`git_status`、`git_diff` 已由每回合 Agent 注册表装配，真实子进程/真实 Git 仓库/网关真 SSE 工具回合均有测试。
- `web_fetch`、4 个后台作业工具保持 partial：前者缺旧 `max_chars` 与 HTML→Markdown，后者缺旧 Redis 跨回合/跨实例持久化语义（详见
  §5.3）。

### 4.3 为什么 IPC 与页面仍无 done

- 65 个 IPC 是旧 Electron preload 的 renderer channel；Rust 桌面没有对应的 IPC 层，现有替代是原生模块/HTTP +
  页面。更新、托盘、通知、2FA、设备身份本轮已真实接线，但都不是旧 channel 的等价协议，且部分只有后端无 UI，因此最多 partial。
- 25 个旧 Vue view 与 13 个 Admin 命名路由在 Rust 中仍没有逐页等价；本轮 API Key 管理落在 Profile 页内而非独立
  `UserApiKeysView`，只能 partial。

## 5. partial（替代 / 部分实现）清单

共 **146** 条：HTTP 88、IPC 18、工具 16、页面 24。每条 `implementation`、`tests`、`notes` 在 JSON 中逐条保存。§5.1–§5.4 保留上一版 110 条的明细；本轮新增 36 条（§5.5）与原表同样计入未关闭。`partial` 全部仍计入未关闭。

### 5.1 HTTP partial（上一版 64 条；本轮新增 24 条见 §5.5）

| 旧条目 id                                                                                             | Rust 替代 / 部分实现                                                     | 工作包   |
|----------------------------------------------------------------------------------------------------|--------------------------------------------------------------------|-------|
| http:POST:/cancel@internal/api/routes_agent.go:311                                                 | POST /v1/sessions/{id}/cancel                                      | P0-1  |
| http:GET:/events@internal/api/routes_agent.go:317                                                  | GET /v1/events                                                     | P0-4  |
| http:GET:/health@internal/api/routes_public.go:38                                                  | GET /healthz                                                       | P1    |
| http:POST:/submit@internal/api/routes_agent.go:301                                                 | POST /v1/sessions/{id}/turns                                       | P0-1  |
| http:GET:/v1/admin/audit-logs@internal/api/admin.go:54                                             | GET /v1/admin/audit                                                | P1    |
| http:GET:/v1/admin/audit-logs@internal/api/routes_admin.go:68                                      | GET /v1/admin/audit                                                | P1    |
| http:GET:/v1/admin/llm-providers@internal/api/routes_admin.go:207                                  | GET /v1/models/providers                                           | P1    |
| http:PUT:/v1/admin/llm-providers/{id}@internal/api/routes_admin.go:208                             | PUT /v1/models/providers/{id}                                      | P1    |
| http:GET:/v1/admin/settings@internal/api/admin.go:139                                              | GET /v1/admin/settings                                             | P1    |
| http:GET:/v1/admin/settings@internal/api/routes_admin.go:225                                       | GET /v1/admin/settings                                             | P1    |
| http:PUT:/v1/admin/settings@internal/api/admin.go:138                                              | PUT /v1/admin/settings/{key}                                       | P1    |
| http:PUT:/v1/admin/settings@internal/api/routes_admin.go:226                                       | PUT /v1/admin/settings/{key}                                       | P1    |
| http:PUT:/v1/admin/users/{id}@internal/api/admin.go:59                                             | PATCH /v1/admin/users/{id}                                         | P1    |
| http:PUT:/v1/admin/users/{id}@internal/api/routes_admin.go:48                                      | PATCH /v1/admin/users/{id}                                         | P1    |
| http:POST:/v1/agent/approval@internal/api/routes_agent.go:56                                       | POST /v1/sessions/{id}/approvals/{tool_call_id}                    | P0-1  |
| http:POST:/v1/agent/cancel@internal/api/routes_agent.go:312                                        | POST /v1/sessions/{id}/cancel                                      | P0-1  |
| http:POST:/v1/agent/submit@internal/api/routes_agent.go:303                                        | POST /v1/sessions/{id}/turns                                       | P0-1  |
| http:PUT:/v1/agents/{id}@internal/api/gateway_router.go:443                                        | PATCH /v1/agents/{id}                                              | P0-1  |
| http:POST:/v1/agents/{id}/run@internal/api/gateway_router.go:446                                   | POST /v1/agents/{id}/run                                           | P0-1  |
| http:POST:/v1/auth/logout@internal/api/routes_auth.go:23                                           | DELETE /v1/auth/session                                            | P0-5B |
| http:GET:/v1/auth/profile@internal/api/routes_auth.go:32                                           | GET /v1/auth/session                                               | P0-5B |
| http:PUT:/v1/auth/profile@internal/api/routes_auth.go:33                                           | PATCH /v1/auth/profile                                             | P0-5B |
| http:POST:/v1/auth/session@internal/api/routes_auth.go:30                                          | POST /v1/auth/session                                              | P0-5B |
| http:GET:/v1/billing/usage@internal/api/gateway_router.go:464                                      | GET /v1/usage                                                      | P1    |
| http:GET:/v1/chat/sessions/{id}/messages@internal/api/routes_proxy.go:355                          | GET /v1/sessions/{id}/messages                                     | P0-4  |
| http:POST:/v1/chat/submit@internal/api/routes_proxy.go:354                                         | POST /v1/sessions/{id}/turns                                       | P0-4  |
| http:GET:/v1/conversations@internal/api/routes_conversation.go:20                                  | GET /v1/sessions                                                   | P0-4  |
| http:POST:/v1/conversations@internal/api/routes_conversation.go:21                                 | POST /v1/sessions                                                  | P0-4  |
| http:DELETE:/v1/conversations/{id}@internal/api/routes_conversation.go:31                          | DELETE /v1/sessions/{id}                                           | P0-4  |
| http:GET:/v1/conversations/{id}@internal/api/routes_conversation.go:22                             | GET /v1/sessions/{id}                                              | P0-4  |
| http:PUT:/v1/conversations/{id}@internal/api/routes_conversation.go:30                             | PATCH /v1/sessions/{id}                                            | P0-4  |
| http:POST:/v1/device-cua/@internal/api/routes_public.go:58                                         | POST /v1/devices/{id}/cua/list、POST /v1/devices/{id}/cua/call      | P0-3  |
| http:POST:/v1/device-fs/ticket@internal/api/routes_agent.go:325                                    | POST /v1/device-fs/ticket                                          | P0-3  |
| http:GET:/v1/events@internal/api/routes_agent.go:318                                               | GET /v1/events                                                     | P0-4  |
| http:GET:/v1/kb@internal/api/routes_proxy.go:263                                                   | GET /v1/knowledge/bases                                            | P1    |
| http:POST:/v1/kb@internal/api/routes_proxy.go:264                                                  | POST /v1/knowledge/bases                                           | P1    |
| http:DELETE:/v1/kb/{id}@internal/api/routes_proxy.go:273                                           | DELETE /v1/knowledge/bases/{kb_id}                                 | P1    |
| http:GET:/v1/kb/{id}@internal/api/routes_proxy.go:271                                              | GET /v1/knowledge/bases/{kb_id}                                    | P1    |
| http:PUT:/v1/kb/{id}@internal/api/routes_proxy.go:272                                              | PATCH /v1/knowledge/bases/{kb_id}                                  | P1    |
| http:GET:/v1/kb/{id}/documents@internal/api/routes_proxy.go:282                                    | GET /v1/knowledge/bases/{kb_id}/documents                          | P1    |
| http:POST:/v1/kb/{id}/documents@internal/api/routes_proxy.go:274                                   | POST /v1/knowledge/bases/{kb_id}/documents                         | P1    |
| http:GET:/v1/kb/{id}/documents/{doc_id}/preview@internal/api/routes_proxy.go:294                   | GET /v1/knowledge/bases/{kb_id}/documents/{doc_id}                 | P1    |
| http:POST:/v1/kb/{id}/query@internal/api/routes_proxy.go:284                                       | GET /v1/knowledge/search                                           | P1    |
| http:GET:/v1/market/catalog@internal/api/market_handler.go:32                                      | GET /v1/market/catalog                                             | P1    |
| http:POST:/v1/market/install@internal/api/market_install.go:229                                    | POST /v1/market/items/{id}/install                                 | P1    |
| http:GET:/v1/media@internal/api/routes_media.go:19                                                 | GET /v1/media                                                      | P1    |
| http:POST:/v1/media@internal/api/routes_media.go:20                                                | POST /v1/media                                                     | P1    |
| http:GET:/v1/media/{id}/download@internal/api/routes_media.go:29                                   | GET /v1/media/{id}/content                                         | P1    |
| http:DELETE:/v1/notifications@internal/api/notifications.go:372                                    | POST /v1/notifications/clear-all                                   | P1    |
| http:POST:/v1/notifications/read@internal/api/notifications.go:370                                 | POST /v1/notifications/{id}/read                                   | P1    |
| http:GET:/v1/notifications/unread@internal/api/notifications.go:369                                | GET /v1/notifications                                              | P1    |
| http:GET:/v1/plugins@internal/api/routes_plugin.go:14                                              | GET /v1/plugins（工具清单/启停）+ /v1/plugins/mcp CRUD/status/health/tools | P0-2  |
| http:GET:/v1/session-map/projects/{id}/diff@internal/api/routes_conversation.go:116                | GET /v1/workspace/git/diff                                         | P1    |
| http:GET:/v1/session-map/projects/{id}/file@internal/api/routes_conversation.go:95                 | GET /v1/workspace/file                                             | P1    |
| http:GET:/v1/session-map/projects/{id}/files@internal/api/routes_conversation.go:91                | GET /v1/workspace/tree                                             | P1    |
| http:GET:/v1/session-map/projects/{id}/files/search@internal/api/routes_conversation.go:94         | GET /v1/workspace/search                                           | P1    |
| http:GET:/v1/session-map/projects/{id}/files/search-content@internal/api/routes_conversation.go:97 | GET /v1/workspace/search                                           | P1    |
| http:GET:/v1/skills@internal/api/skill_handler.go:30                                               | GET /v1/skills                                                     | P1    |
| http:GET:/v1/skills/@internal/api/skill_handler.go:31                                              | GET /v1/skills                                                     | P1    |
| http:DELETE:/v1/skills/{name}@internal/api/skill_handler.go:34                                     | DELETE /v1/skills/{id}                                             | P1    |
| http:PUT:/v1/skills/{name}@internal/api/skill_handler.go:37                                        | PATCH /v1/skills/{id}                                              | P1    |
| http:PATCH:/v1/skills/{name}/meta@internal/api/skill_handler.go:47                                 | PATCH /v1/skills/{id}                                              | P1    |
| http:GET:/v1/system/health@internal/api/routes_system.go:34                                        | GET /healthz                                                       | P1    |
| http:GET:/ws/device-fs@internal/api/routes_agent.go:324                                            | GET /ws/device-fs                                                  | P0-3  |

### 5.2 Desktop IPC partial（上一版 16 条；本轮新增 2 条见 §5.5）

| 旧条目 id                                | Rust 替代                                                                                    | 工作包   | 验收测试路径                                                                                                                                                                                    |
|---------------------------------------|--------------------------------------------------------------------------------------------|-------|-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| ipc:desktop:begin-two-factor          | 登记/生成 TOTP 密钥：POST /v1/auth/two-factor/setup + Profile 安全区（无 renderer IPC）                 | P0-5B | rust/crates/chiron-gateway/tests/two_factor.rs<br>rust/crates/chiron-client/tests/two_factor.rs<br>rust/crates/chiron-ui/src/pages/profile.rs<br>rust/crates/chiron-ui/src/pages/login.rs |
| ipc:desktop:check-update              | 原生 UpdateHost::check（启动检查 + Settings 更新区；无 renderer IPC）                                   | P0-5A | rust/crates/chiron-desktop/src/update_host.rs<br>rust/crates/chiron-ui/src/pages/settings.rs                                                                                              |
| ipc:desktop:clear-token               | native DpapiTokenPersistence (token_store.rs)                                              | P0-5B | rust/crates/chiron-desktop/src/token_store.rs                                                                                                                                             |
| ipc:desktop:confirm-two-factor        | 启用 2FA：POST /v1/auth/two-factor/enable + Profile 安全区（无 renderer IPC）                       | P0-5B | rust/crates/chiron-gateway/tests/two_factor.rs<br>rust/crates/chiron-client/tests/two_factor.rs<br>rust/crates/chiron-ui/src/pages/profile.rs<br>rust/crates/chiron-ui/src/pages/login.rs |
| ipc:desktop:disable-two-factor        | 停用 2FA：POST /v1/auth/two-factor/disable + Profile 安全区（无 renderer IPC）                      | P0-5B | rust/crates/chiron-gateway/tests/two_factor.rs<br>rust/crates/chiron-client/tests/two_factor.rs<br>rust/crates/chiron-ui/src/pages/profile.rs<br>rust/crates/chiron-ui/src/pages/login.rs |
| ipc:desktop:get-device-bridge-status  | 桌面 DeviceBridgeHandle/BridgeStatus（内部生命周期状态；无 Settings UI）                                 | P0-3  | rust/crates/chiron-desktop/src/device/tests.rs<br>rust/crates/chiron-desktop/src/device/real_server_tests.rs                                                                              |
| ipc:desktop:get-device-id             | 桌面设备身份（按 server audience 的 DPAPI Ed25519 设备 id/key；无 UI 与 renderer IPC）                    | P0-3  | rust/crates/chiron-desktop/src/device/tests.rs                                                                                                                                            |
| ipc:desktop:get-token                 | native DpapiTokenPersistence (token_store.rs)                                              | P0-5B | rust/crates/chiron-desktop/src/token_store.rs                                                                                                                                             |
| ipc:desktop:get-two-factor-status     | 状态：GET /v1/auth/two-factor + Profile 状态/登录第二因素挑战（无 renderer IPC）                           | P0-5B | rust/crates/chiron-gateway/tests/two_factor.rs<br>rust/crates/chiron-client/tests/two_factor.rs<br>rust/crates/chiron-ui/src/pages/profile.rs<br>rust/crates/chiron-ui/src/pages/login.rs |
| ipc:desktop:install-update            | 原生 UpdateHost::prepare/install_now（Settings 更新区；无 renderer IPC）                            | P0-5A | rust/crates/chiron-desktop/src/update_host.rs<br>rust/crates/chiron-ui/src/pages/settings.rs                                                                                              |
| ipc:desktop:notify-native             | 原生 NotificationService/NotificationPoller + chiron-platform NativeNotifier（无 renderer IPC） | P0-5A | rust/crates/chiron-desktop/src/notifications.rs<br>rust/crates/chiron-platform/src/notify.rs                                                                                              |
| ipc:desktop:regenerate-recovery-codes | 恢复码：POST /v1/auth/two-factor/recovery-codes/regenerate + Profile 安全区（无 renderer IPC）       | P0-5B | rust/crates/chiron-gateway/tests/two_factor.rs<br>rust/crates/chiron-client/tests/two_factor.rs<br>rust/crates/chiron-ui/src/pages/profile.rs<br>rust/crates/chiron-ui/src/pages/login.rs |
| ipc:desktop:save-token                | native DpapiTokenPersistence (token_store.rs)                                              | P0-5B | rust/crates/chiron-desktop/src/token_store.rs                                                                                                                                             |
| ipc:desktop:set-mode                  | config v2 ConnectionSettings.mode (local/remote)                                           | P0-5A | rust/crates/chiron-desktop/src/main.rs                                                                                                                                                    |
| ipc:desktop:tray-unread               | 原生 TraySignal + NotificationService 未读同步（托盘线程；无 renderer IPC）                              | P0-5A | rust/crates/chiron-desktop/src/notifications.rs<br>rust/crates/chiron-platform/src/tray.rs                                                                                                |
| ipc:desktop:update-status             | 原生 UpdateHost::last_result/startup_result 注入 UpdateSettingsSource（无 renderer IPC）          | P0-5A | rust/crates/chiron-desktop/src/update_host.rs<br>rust/crates/chiron-ui/src/pages/settings.rs                                                                                              |

### 5.3 静态工具 partial（上一版 11 条；本轮新增 5 条见 §5.5）

| 旧条目 id                      | Rust 替代工具                                       | 工作包  | 缺口（详见 JSON notes）                                                                                                                                                                         |
|-----------------------------|-------------------------------------------------|------|-------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| tool:web/web_fetch          | engine web_fetch tool（tools::web::WebFetchTool） | P0-1 | 同名工具已注册进 Agent 注册表，真实 HTTP GET 带 SSRF/私网/重定向/类型/大小/超时/取消限制与内联测试；但旧工具支持 URL+max_chars 并把 HTML 渲染为 Markdown，Rust 目前只接受 url(+timeout_ms) 并返回原始文本/JSON，缺 max_chars 与 HTML→Markdown，故 partial。 |
| tool:fs_read/read_file      | engine workspace tool read_file                 | P0-1 | 同名工作区工具已注册且 Agent 可调用（路径守卫/大小与二进制限制/审批策略），并有真实工作区测试；旧 read_file 的 offset/limit 分页参数与返回契约未实现，故 partial。                                                                                    |
| tool:fs_read/ls             | engine workspace tool list_files                | P0-1 | 由工作区 list_files 承担并注册进 Agent 注册表（深度/条数/结果上限，含真实工作区测试）；旧 ls 名称、参数与返回未逐项等价，故 partial。                                                                                                       |
| tool:fs_read/grep_files     | engine workspace tool search_files              | P0-1 | 内容检索由工作区 search_files 承担（逐行匹配、二进制/敏感/大文件跳过、深度与结果上限），已注册进 Agent 注册表；旧 grep_files 的名称、参数与正则语义未保留，故 partial。                                                                                 |
| tool:fs_read/search_files   | engine workspace tool search_files              | P0-1 | 同名工作区 search_files 已注册并有真实工作区测试；旧 search_files 的参数/结果契约未逐项等价，故 partial。                                                                                                                   |
| tool:fs_write/write_file    | engine workspace tool write_file                | P0-1 | 同名工作区工具已注册、需审批并带原子写/大小限制测试；旧 append 等参数与返回契约未实现，故 partial。                                                                                                                                |
| tool:fs_write/edit_file     | engine workspace tool edit_file                 | P0-1 | 同名工作区工具已注册、需审批并带唯一匹配/行尾/BOM 保留与拒绝路径测试；旧参数/返回契约未逐项等价，故 partial。                                                                                                                            |
| tool:jobs/run_in_background | engine run_in_background tool（tools::jobs）      | P0-1 | 同名工具已注册进 Agent 注册表，真实后台子进程、会话隔离、输出读取、整棵进程树终止与回合结束清理均有引擎/网关测试；但旧 jobs 把作业持久化到 Redis（跨回合/跨实例、可重启后查询 kill），Rust 仅每回合内存 JobManager，回合结束即清理、job_id 不可跨回合使用，故 partial。                          |
| tool:jobs/job_output        | engine job_output tool（tools::jobs）             | P0-1 | 同名工具已注册进 Agent 注册表，真实后台子进程、会话隔离、输出读取、整棵进程树终止与回合结束清理均有引擎/网关测试；但旧 jobs 把作业持久化到 Redis（跨回合/跨实例、可重启后查询 kill），Rust 仅每回合内存 JobManager，回合结束即清理、job_id 不可跨回合使用，故 partial。                          |
| tool:jobs/job_kill          | engine job_kill tool（tools::jobs）               | P0-1 | 同名工具已注册进 Agent 注册表，真实后台子进程、会话隔离、输出读取、整棵进程树终止与回合结束清理均有引擎/网关测试；但旧 jobs 把作业持久化到 Redis（跨回合/跨实例、可重启后查询 kill），Rust 仅每回合内存 JobManager，回合结束即清理、job_id 不可跨回合使用，故 partial。                          |
| tool:jobs/job_list          | engine job_list tool（tools::jobs）               | P0-1 | 同名工具已注册进 Agent 注册表，真实后台子进程、会话隔离、输出读取、整棵进程树终止与回合结束清理均有引擎/网关测试；但旧 jobs 把作业持久化到 Redis（跨回合/跨实例、可重启后查询 kill），Rust 仅每回合内存 JobManager，回合结束即清理、job_id 不可跨回合使用，故 partial。                          |

### 5.4 页面 partial（上一版 19 条；本轮新增 5 条见 §5.5）

| 旧条目 id                 | Rust 页面/接管页面                                                           | 工作包   | 实现路径                                                                                                                                                                                   | 验收测试路径                                                                                                                                       |
|------------------------|------------------------------------------------------------------------|-------|----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------|----------------------------------------------------------------------------------------------------------------------------------------------|
| view:AgentsView        | Rust page AgentsView (agents.rs) + AppShell wiring                     | P1    | rust/crates/chiron-ui/src/pages/agents.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs                                                  | rust/crates/chiron-ui/src/pages/agents.rs                                                                                                    |
| view:BillingView       | Rust page BillingView (billing.rs) + AppShell wiring                   | P1    | rust/crates/chiron-ui/src/pages/billing.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs                                                 | rust/crates/chiron-ui/src/pages/billing.rs                                                                                                   |
| view:ChatView          | Rust page ChatView (chat.rs) + AppShell wiring                         | P0-4  | rust/crates/chiron-ui/src/chat.rs<br>rust/crates/chiron-ui/src/shell/chat_view.rs<br>rust/crates/chiron-ui/src/shell/pages.rs                                                          | rust/crates/chiron-ui/src/chat.rs                                                                                                            |
| view:HomeView          | Rust page HomeView (home.rs) + AppShell wiring                         | P0-4  | rust/crates/chiron-ui/src/pages/home.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs                                                    | rust/crates/chiron-ui/src/pages/home.rs                                                                                                      |
| view:KnowledgeView     | Rust page KnowledgeView (knowledge.rs) + AppShell wiring               | P1    | rust/crates/chiron-ui/src/pages/knowledge.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs                                               | rust/crates/chiron-ui/src/pages/knowledge.rs                                                                                                 |
| view:LoginView         | Rust page LoginView（口令 + TOTP/恢复码第二因素挑战）                               | P0-5B | rust/crates/chiron-ui/src/pages/login.rs<br>rust/crates/chiron-client/src/two_factor.rs                                                                                                | rust/crates/chiron-ui/src/pages/login.rs<br>rust/crates/chiron-gateway/tests/two_factor.rs                                                   |
| view:MarketView        | Rust page MarketView (market.rs) + AppShell wiring                     | P1    | rust/crates/chiron-ui/src/pages/market.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs                                                  | rust/crates/chiron-ui/src/pages/market.rs                                                                                                    |
| view:MediaView         | Rust page MediaView (media.rs) + AppShell wiring                       | P1    | rust/crates/chiron-ui/src/pages/media.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs                                                   | rust/crates/chiron-ui/src/pages/media.rs                                                                                                     |
| view:MemoryView        | Rust page MemoryView (memory.rs) + AppShell wiring                     | P1    | rust/crates/chiron-ui/src/pages/memory.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs                                                  | rust/crates/chiron-ui/src/pages/memory.rs                                                                                                    |
| view:ModelsView        | Rust page ModelsView (models.rs) + AppShell wiring                     | P1    | rust/crates/chiron-ui/src/pages/models.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs                                                  | rust/crates/chiron-ui/src/pages/models.rs                                                                                                    |
| view:NotificationsView | Rust page NotificationsView (notifications.rs) + AppShell wiring       | P1    | rust/crates/chiron-ui/src/pages/notifications.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs                                           | rust/crates/chiron-ui/src/pages/notifications.rs                                                                                             |
| view:PluginsView       | Rust page PluginsView (plugins.rs) + AppShell wiring                   | P0-2  | rust/crates/chiron-ui/src/pages/plugins.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs                                                 | rust/crates/chiron-ui/src/pages/plugins.rs                                                                                                   |
| view:ProfileView       | Rust page ProfileView (profile.rs) + AppShell wiring                   | P0-5B | rust/crates/chiron-gateway/src/two_factor.rs<br>rust/crates/chiron-ui/src/pages/profile.rs<br>rust/crates/chiron-client/src/two_factor.rs<br>rust/crates/chiron-client/src/api_keys.rs | rust/crates/chiron-ui/src/pages/profile.rs<br>rust/crates/chiron-gateway/tests/two_factor.rs<br>rust/crates/chiron-gateway/tests/api_keys.rs |
| view:SkillsView        | Rust page SkillsView (skills.rs) + AppShell wiring                     | P1    | rust/crates/chiron-ui/src/pages/skills.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs                                                  | rust/crates/chiron-ui/src/pages/skills.rs                                                                                                    |
| view:UserApiKeysView   | ProfileView 内的 API Key 区域（非独立 /api-keys 页面）                            | P0-5B | rust/crates/chiron-ui/src/pages/profile.rs                                                                                                                                             | rust/crates/chiron-ui/src/pages/profile.rs                                                                                                   |
| admin:AdminProviders   | Rust Models page provider management (models.rs); not /admin/providers | P1    | rust/crates/chiron-ui/src/pages/models.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs                                                  | rust/crates/chiron-ui/src/pages/models.rs                                                                                                    |
| admin:AdminUsers       | Rust Admin page Users tab (admin.rs)                                   | P1    | rust/crates/chiron-ui/src/pages/admin.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs                                                   | rust/crates/chiron-ui/src/pages/admin.rs                                                                                                     |
| admin:AdminAudit       | Rust Admin page Audit tab (admin.rs)                                   | P1    | rust/crates/chiron-ui/src/pages/admin.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs                                                   | rust/crates/chiron-ui/src/pages/admin.rs                                                                                                     |
| admin:AdminSettings    | Rust Admin page Settings tab (admin.rs)                                | P1    | rust/crates/chiron-ui/src/pages/admin.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs                                                   | rust/crates/chiron-ui/src/pages/admin.rs                                                                                                     |

> 页面 partial 的验收测试是页面模块内联测试；`shell/page_host.rs`/`pages.rs` 等作为 AppShell 接线证据。旧 Vue
> 的完整交互、边界状态与后端契约并未逐项等价，所以全部保持 partial。

### 5.5 本轮新增 partial（36 条；pending → partial）

这 36 条全部是**新证据只够 partial、不够 done**：旧路径/方法/返回或工具参数契约不同，或仅后端/客户端/平台 helper。完整 `implementation`/`tests`/`notes` 见 JSON；首条测试路径如下（其余测试路径同见 JSON）。

| 类别 | 旧条目 id | Rust 映射 / 替代 | 工作包 | 首条测试路径 |
| --- | --- | --- | --- | --- |
| HTTP | `http:GET:/media/s/{assetID}@internal/api/routes_media.go:39` | GET /media/s/{token}（原 /media/s/{assetID}） | P1 | `rust/crates/chiron-gateway/tests/media_complete.rs` |
| HTTP | `http:GET:/v1/admin/database/status@internal/api/admin_ops.go:26` | GET /v1/admin/database/status | P1 | `rust/crates/chiron-gateway/tests/system_admin.rs` |
| HTTP | `http:GET:/v1/admin/database/status@internal/api/routes_admin.go:142` | GET /v1/admin/database/status | P1 | `rust/crates/chiron-gateway/tests/system_admin.rs` |
| HTTP | `http:GET:/v1/admin/diagnostics@internal/api/admin.go:79` | GET /v1/admin/diagnostics | P1 | `rust/crates/chiron-gateway/tests/system_admin.rs` |
| HTTP | `http:GET:/v1/admin/diagnostics@internal/api/routes_admin.go:58` | GET /v1/admin/diagnostics | P1 | `rust/crates/chiron-gateway/tests/system_admin.rs` |
| HTTP | `http:GET:/v1/admin/diagnostics/summary@internal/api/admin.go:82` | GET /v1/admin/diagnostics/summary | P1 | `rust/crates/chiron-gateway/tests/system_admin.rs` |
| HTTP | `http:GET:/v1/admin/diagnostics/summary@internal/api/routes_admin.go:73` | GET /v1/admin/diagnostics/summary | P1 | `rust/crates/chiron-gateway/tests/system_admin.rs` |
| HTTP | `http:GET:/v1/admin/monitor/overview@internal/api/admin.go:108` | GET /v1/admin/monitor/overview | P1 | `rust/crates/chiron-gateway/tests/system_admin.rs` |
| HTTP | `http:GET:/v1/admin/monitor/overview@internal/api/routes_admin.go:169` | GET /v1/admin/monitor/overview | P1 | `rust/crates/chiron-gateway/tests/system_admin.rs` |
| HTTP | `http:GET:/v1/admin/service@internal/api/admin.go:143` | GET /v1/admin/service | P1 | `rust/crates/chiron-gateway/tests/system_admin.rs` |
| HTTP | `http:GET:/v1/admin/service@internal/api/routes_admin.go:231` | GET /v1/admin/service | P1 | `rust/crates/chiron-gateway/tests/system_admin.rs` |
| HTTP | `http:GET:/v1/admin/system@internal/api/admin.go:70` | GET /v1/admin/system | P1 | `rust/crates/chiron-gateway/tests/system_admin.rs` |
| HTTP | `http:GET:/v1/admin/system@internal/api/routes_admin.go:56` | GET /v1/admin/system | P1 | `rust/crates/chiron-gateway/tests/system_admin.rs` |
| HTTP | `http:POST:/v1/kb/{id}/build@internal/api/routes_proxy.go:283` | POST /v1/knowledge/documents/{doc_id}/ingest（文档级） | P1 | `rust/crates/chiron-gateway/tests/knowledge_ingest.rs` |
| HTTP | `http:POST:/v1/kb/{id}/reindex@internal/api/routes_proxy.go:317` | POST /v1/knowledge/documents/{doc_id}/ingest（文档级） | P1 | `rust/crates/chiron-gateway/tests/knowledge_ingest.rs` |
| HTTP | `http:GET:/v1/kb/{id}/status@internal/api/routes_proxy.go:306` | GET /v1/knowledge/documents/{doc_id}/ingest 或 /v1/knowledge/ingest-jobs/{job_id} | P1 | `rust/crates/chiron-gateway/tests/knowledge_ingest.rs` |
| HTTP | `http:POST:/v1/media/copy@internal/api/routes_media.go:27` | POST /v1/media/{id}/copy | P1 | `rust/crates/chiron-gateway/tests/media_complete.rs` |
| HTTP | `http:GET:/v1/media/folders@internal/api/routes_media.go:22` | GET /v1/media/folders | P1 | `rust/crates/chiron-gateway/tests/media_complete.rs` |
| HTTP | `http:POST:/v1/media/folders@internal/api/routes_media.go:21` | POST /v1/media/folders | P1 | `rust/crates/chiron-gateway/tests/media_complete.rs` |
| HTTP | `http:POST:/v1/media/{id}/share@internal/api/routes_media.go:30` | POST /v1/media/{id}/shares | P1 | `rust/crates/chiron-gateway/tests/media_complete.rs` |
| HTTP | `http:POST:/v1/media/{id}/sign@internal/api/routes_media.go:38` | POST /v1/media/{id}/shares + GET /media/s/{token} | P1 | `rust/crates/chiron-gateway/tests/media_complete.rs` |
| HTTP | `http:POST:/v1/memory/organize@internal/api/routes_proxy.go:401` | POST /v1/memories/consolidate | P1 | `rust/crates/chiron-gateway/tests/memory_automation.rs` |
| HTTP | `http:POST:/v1/memory/search@internal/api/routes_proxy.go:400` | GET /v1/memories?q=... | P1 | `rust/crates/chiron-gateway/tests/memory.rs` |
| HTTP | `http:POST:/v1/plugins/{name}/test@internal/api/routes_plugin.go:23` | GET /v1/plugins/mcp/{id}/health / status / tools | P0-2 | `rust/crates/chiron-gateway/tests/mcp_plugins.rs` |
| IPC | `ipc:desktop:get-device-settings` | Settings 设备区只读状态（无旧 IPC 通道） | P0-3 | `rust/crates/chiron-ui/src/pages/settings_device.rs` |
| IPC | `ipc:desktop:get-global-shortcuts` | config.json hotkeys + desktop hotkey_host（无旧 IPC 通道） | P0-5A | `rust/crates/chiron-desktop/src/hotkey_host.rs` |
| 工具 | `tool:shell/execute_python` | execute_python（tools/python.rs） | P0-1 | `rust/crates/chiron-engine/tests/tools_runtime.rs` |
| 工具 | `tool:git/git_log` | git_log（tools/git.rs + workspace.git_log） | P0-1 | `rust/crates/chiron-engine/tests/git_tools.rs` |
| 工具 | `tool:git/git_commit` | git_commit（tools/git.rs + workspace.git_commit）；额外 git_restore | P0-1 | `rust/crates/chiron-engine/tests/git_tools.rs` |
| 工具 | `tool:git/git_branch` | git_branch（tools/git.rs + workspace.git_branch） | P0-1 | `rust/crates/chiron-engine/tests/git_tools.rs` |
| 工具 | `tool:planning/todo_write` | todo_write（tools/todo.rs） | P0-1 | `rust/crates/chiron-engine/tests/tools_runtime.rs` |
| 页面 | `view:KnowledgeDetailView` | Knowledge 页内详情（选中 KB/文档、编辑、摄取/分块/检索） | P1 | `rust/crates/chiron-ui/src/pages/knowledge.rs` |
| 页面 | `view:NotFoundView` | Rust 404（pages/not_found.rs + AppShell unknown route） | P1 | `rust/crates/chiron-ui/src/pages/not_found.rs` |
| 页面 | `view:SchemaMismatchView` | Rust SchemaMismatch（pages/schema_mismatch.rs + AppShell meta gate） | P1 | `rust/crates/chiron-ui/src/pages/schema_mismatch.rs` |
| 页面 | `view:StartupCenterView` | Rust StartupCenter（pages/startup_center.rs + AppShell /startup） | P1 | `rust/crates/chiron-ui/src/pages/startup_center.rs` |
| 页面 | `view:WelcomeView` | Rust Welcome（pages/welcome.rs + AppShell /welcome） | P1 | `rust/crates/chiron-ui/src/pages/welcome.rs` |

未升级为 done 的典型原因：媒体库使用 `/{id}/copy`、`/shares`、文件夹单级信封/不保留长路径；Memory 使用 `/v1/memories/*` 新域且无 UI/向量；Admin 系统面只有只读 GET 且字段是子集；知识摄取为文档级 ingest 而非 KB 级 build/reindex/status；`git_log` 默认 limit 20 且返回 `commits[].subject`、`git_commit` 缺 credential/remote/push、`git_branch` 不再无参列出分支；`execute_python` 为非沙箱本机 Python、`todo_write` 仅进程内且无共享看板；设备和全局快捷键没有旧 IPC channel，Welcome/StartupCenter/404/SchemaMismatch 不是旧独立路由。

此外刷新了既有 partial 的证据/备注（状态不变）：`ChatView`（附件 UI + 审批跨刷新/重启恢复）、`KnowledgeView`（摄取/分块/关键词检索）、`MediaView`（媒体库同页落地）、`MemoryView`（自动化后端无 UI）、`PluginsView`（MCP 配置 UI）、`NotificationsView`（托盘/原生通知）、`ProfileView`（Hello 仅平台 helper）、HTTP `/v1/media`、`/v1/kb/*`、`/v1/plugins`、`/v1/admin/settings`（含 `local_bootstrap` Settings 开关）、`/v1/auth/session`、`/v1/agent/approval`（恢复/持久化并发）；并更新相关 pending 备注，说明已落地能力与剩余缺口。CUA 驱动打包/真实 MCP 握手/同意/预览脱敏和 Windows Hello 平台 helper 存在，但 CUA 仍仅经设备数据面/本地 opt-in，不新增旧契约 done。

## 6. 未做（pending）清单

共 **534** 条：HTTP 418、IPC 47、静态工具 55、页面 14。`implementation` 与 `tests` 为空；备注说明缺口。完整 item 以 JSON 为准。

### 6.1 HTTP pending（418 条）

按第一段路径分组：

| 域                             | pending 条数 |
|-------------------------------|------------|
| /v1                           | 414        |
| root（/metrics、/ready、/search） | 3        |
| /docs                         | 1        |
| /media                        | 0        |

<details>
<summary>418 条 HTTP pending 的完整 id（点击展开）</summary>

```text
http:DELETE:/v1/admin/api-keys/{id}@internal/api/admin.go:135
http:DELETE:/v1/admin/api-keys/{id}@internal/api/routes_admin.go:198
http:DELETE:/v1/admin/models/{id}@internal/api/admin_ops.go:41
http:DELETE:/v1/admin/models/{id}@internal/api/routes_admin.go:220
http:DELETE:/v1/admin/personas/{id}@internal/api/admin.go:76
http:DELETE:/v1/admin/personas/{id}@internal/api/routes_admin.go:118
http:DELETE:/v1/admin/shares/{id}@internal/api/routes_admin.go:156
http:DELETE:/v1/admin/shares@internal/api/routes_admin.go:159
http:DELETE:/v1/admin/users/{id}@internal/api/admin.go:60
http:DELETE:/v1/admin/users/{id}@internal/api/routes_admin.go:49
http:DELETE:/v1/conversations/{id}/collaboration/members/me@internal/api/collab_handler.go:46
http:DELETE:/v1/conversations/{id}/collaboration/members/{uid}@internal/api/collab_handler.go:47
http:DELETE:/v1/conversations/{id}/share@internal/api/routes_conversation.go:61
http:DELETE:/v1/git/credentials/{id}@internal/api/git_credentials.go:124
http:DELETE:/v1/im/connections/{id}@internal/api/im_handler.go:62
http:DELETE:/v1/kb/{id}/documents@internal/api/routes_proxy.go:318
http:DELETE:/v1/market/install/{source}/{kind}/{id}@internal/api/market_install.go:230
http:DELETE:/v1/market/sources/{id}@internal/api/market_handler.go:41
http:DELETE:/v1/memory/conflicts/{conflict_id}@internal/api/routes_proxy.go:406
http:DELETE:/v1/memory/profile/{id}@internal/api/routes_proxy.go:395
http:DELETE:/v1/plugins/{name}/oauth@internal/api/routes_plugin.go:30
http:DELETE:/v1/plugins/{name}@internal/api/routes_plugin.go:24
http:DELETE:/v1/session-map/projects/{id}/sessions/{sid}@internal/api/routes_conversation.go:85
http:DELETE:/v1/session-map/projects/{id}@internal/api/routes_conversation.go:82
http:DELETE:/v1/session-map/workspaces/{id}@internal/api/routes_conversation.go:69
http:DELETE:/v1/superagent/takeovers/{id}@internal/api/routes_superagent.go:528
http:GET:/docs/@internal/api/routes_public.go:43
http:GET:/metrics@internal/api/routes_public.go:40
http:GET:/ready@internal/api/routes_public.go:47
http:GET:/search@internal/api/routes_public.go:26
http:GET:/v1/activities@internal/api/gateway_router.go:403
http:GET:/v1/admin/api-keys@internal/api/admin.go:130
http:GET:/v1/admin/api-keys@internal/api/routes_admin.go:192
http:GET:/v1/admin/audit-logs/export.csv@internal/api/admin.go:55
http:GET:/v1/admin/audit-logs/export.csv@internal/api/routes_admin.go:69
http:GET:/v1/admin/billing/price-coverage@internal/api/routes_admin.go:83
http:GET:/v1/admin/billing/price-sources@internal/api/routes_admin.go:87
http:GET:/v1/admin/cache/stats@internal/api/admin.go:103
http:GET:/v1/admin/cache/stats@internal/api/routes_admin.go:162
http:GET:/v1/admin/components/events@internal/api/degraded_handler.go:211
http:GET:/v1/admin/components/events@internal/api/routes_system.go:72
http:GET:/v1/admin/components/{id}/config@internal/api/degraded_handler.go:213
http:GET:/v1/admin/components/{id}/config@internal/api/routes_system.go:74
http:GET:/v1/admin/components/{id}/logs@internal/api/degraded_handler.go:215
http:GET:/v1/admin/components/{id}/logs@internal/api/routes_system.go:76
http:GET:/v1/admin/components@internal/api/degraded_handler.go:210
http:GET:/v1/admin/components@internal/api/routes_system.go:71
http:GET:/v1/admin/database/configs@internal/api/admin_ops.go:25
http:GET:/v1/admin/database/configs@internal/api/routes_admin.go:143
http:GET:/v1/admin/deps/jobs/{id}@internal/api/deps_admin.go:647
http:GET:/v1/admin/deps/jobs@internal/api/deps_admin.go:646
http:GET:/v1/admin/deps/list@internal/api/deps_admin.go:644
http:GET:/v1/admin/deps/search@internal/api/deps_admin.go:645
http:GET:/v1/admin/deps/snapshots@internal/api/deps_admin.go:648
http:GET:/v1/admin/diagnostics/extensions@internal/api/admin.go:86
http:GET:/v1/admin/diagnostics/extensions@internal/api/routes_admin.go:76
http:GET:/v1/admin/engines@internal/api/admin.go:110
http:GET:/v1/admin/engines@internal/api/routes_admin.go:60
http:GET:/v1/admin/export@internal/api/admin.go:116
http:GET:/v1/admin/export@internal/api/routes_admin.go:66
http:GET:/v1/admin/gateway/breakers@internal/api/admin.go:126
http:GET:/v1/admin/gateway/breakers@internal/api/routes_admin.go:188
http:GET:/v1/admin/kb@internal/api/routes_admin.go:103
http:GET:/v1/admin/kms/status@internal/api/routes_admin.go:203
http:GET:/v1/admin/knowledge@internal/api/admin.go:148
http:GET:/v1/admin/knowledge@internal/api/routes_admin.go:236
http:GET:/v1/admin/mail@internal/api/admin.go:112
http:GET:/v1/admin/mail@internal/api/routes_admin.go:62
http:GET:/v1/admin/metrics@internal/api/admin.go:53
http:GET:/v1/admin/metrics@internal/api/routes_admin.go:42
http:GET:/v1/admin/models@internal/api/admin_ops.go:35
http:GET:/v1/admin/models@internal/api/routes_admin.go:214
http:GET:/v1/admin/monitor/history@internal/api/admin.go:118
http:GET:/v1/admin/monitor/history@internal/api/routes_admin.go:171
http:GET:/v1/admin/onboarding/funnel@internal/api/admin.go:88
http:GET:/v1/admin/onboarding/funnel@internal/api/routes_admin.go:98
http:GET:/v1/admin/performance@internal/api/admin.go:106
http:GET:/v1/admin/performance@internal/api/routes_admin.go:165
http:GET:/v1/admin/personas@internal/api/admin.go:73
http:GET:/v1/admin/personas@internal/api/routes_admin.go:115
http:GET:/v1/admin/plugin-allowlist@internal/api/routes_admin.go:244
http:GET:/v1/admin/queue@internal/api/admin.go:98
http:GET:/v1/admin/queue@internal/api/routes_admin.go:148
http:GET:/v1/admin/redis/slow-log@internal/api/admin_ops.go:31
http:GET:/v1/admin/redis/slow-log@internal/api/routes_admin.go:133
http:GET:/v1/admin/redis@internal/api/admin.go:93
http:GET:/v1/admin/redis@internal/api/routes_admin.go:127
http:GET:/v1/admin/retention@internal/api/admin.go:121
http:GET:/v1/admin/retention@internal/api/routes_admin.go:176
http:GET:/v1/admin/shares@internal/api/routes_admin.go:155
http:GET:/v1/admin/storage@internal/api/admin.go:90
http:GET:/v1/admin/storage@internal/api/routes_admin.go:122
http:GET:/v1/admin/usage/catalog@internal/api/routes_admin.go:79
http:GET:/v1/admin/users/{id}@internal/api/admin.go:58
http:GET:/v1/admin/users/{id}@internal/api/routes_admin.go:44
http:GET:/v1/agent/interactions/stream@internal/api/routes_agent.go:100
http:GET:/v1/agent/interactions@internal/api/routes_agent.go:98
http:GET:/v1/agent/output-controls@internal/api/routes_agent.go:77
http:GET:/v1/agent/sessions/{session_id}/interactions@internal/api/routes_agent.go:92
http:GET:/v1/agents/sessions/{id}@internal/api/gateway_router.go:448
http:GET:/v1/agents/sessions@internal/api/gateway_router.go:447
http:GET:/v1/audio/availability@internal/api/gateway_router.go:433
http:GET:/v1/billing/prices@internal/api/gateway_router.go:472
http:GET:/v1/billing/routing-suggestions@internal/api/gateway_router.go:474
http:GET:/v1/billing/usage/export.csv@internal/api/gateway_router.go:467
http:GET:/v1/capabilities@internal/api/routes_proxy.go:378
http:GET:/v1/chat/sessions/{id}/tool-calls/{tcID}/output@internal/api/routes_conversation.go:40
http:GET:/v1/checkpoints/{cid}/index-patch/{sha}@internal/api/routes_proxy.go:426
http:GET:/v1/collab/config@internal/api/collab_handler.go:41
http:GET:/v1/commands@internal/api/zcode_plugins_handler.go:27
http:GET:/v1/compositions@internal/api/routes_proxy.go:367
http:GET:/v1/conversations/{id}/collaboration@internal/api/collab_handler.go:42
http:GET:/v1/conversations/{id}/fork-points@internal/api/routes_conversation.go:26
http:GET:/v1/conversations/{id}/plan/epoch@internal/api/routes_conversation.go:55
http:GET:/v1/conversations/{id}/plan@internal/api/routes_conversation.go:49
http:GET:/v1/conversations/{id}/share@internal/api/routes_conversation.go:60
http:GET:/v1/git/credentials/available@internal/api/git_credentials.go:125
http:GET:/v1/git/credentials@internal/api/git_credentials.go:120
http:GET:/v1/im/connections/{id}/chats@internal/api/im_handler.go:67
http:GET:/v1/im/connections/{id}/profile@internal/api/im_profile.go:14
http:GET:/v1/im/connections@internal/api/im_handler.go:59
http:GET:/v1/internal/agent-config@internal/api/routes_public.go:74
http:GET:/v1/internal/db/health@internal/api/routes_public.go:105
http:GET:/v1/internal/engine-config@internal/api/routes_public.go:49
http:GET:/v1/internal/knowledge-config@internal/api/routes_public.go:69
http:GET:/v1/internal/knowledge-model@internal/api/routes_public.go:64
http:GET:/v1/internal/model-routes@internal/api/routes_public.go:79
http:GET:/v1/internal/projects/{id}/git/credentials@internal/api/gateway_router.go:422
http:GET:/v1/internal/python/health@internal/api/routes_public.go:107
http:GET:/v1/internal/redis/health@internal/api/routes_public.go:112
http:GET:/v1/internal/storage/list@internal/api/routes_public.go:127
http:GET:/v1/internal/storage/read@internal/api/routes_public.go:125
http:GET:/v1/jobs/{job_id}@internal/api/routes_agent.go:107
http:GET:/v1/jobs@internal/api/routes_agent.go:106
http:GET:/v1/kb/admin/list@internal/api/routes_proxy.go:270
http:GET:/v1/kb/settings@internal/api/routes_proxy.go:267
http:GET:/v1/kb/{id}/stats@internal/api/routes_proxy.go:311
http:GET:/v1/knowledge/{id}/stats@internal/api/routes_proxy.go:312
http:GET:/v1/market/install@internal/api/market_install.go:231
http:GET:/v1/market/items/{source}/{id}@internal/api/market_handler.go:33
http:GET:/v1/market/sources@internal/api/market_handler.go:39
http:GET:/v1/memory/conflicts@internal/api/routes_proxy.go:404
http:GET:/v1/memory/organize/status@internal/api/routes_proxy.go:402
http:GET:/v1/memory/profile@internal/api/routes_proxy.go:392
http:GET:/v1/memory/summaries@internal/api/routes_proxy.go:403
http:GET:/v1/metrics@internal/api/routes_system.go:44
http:GET:/v1/onboarding@internal/api/onboarding_handler.go:66
http:GET:/v1/personas@internal/api/routes_conversation.go:36
http:GET:/v1/plugins/authorization@internal/api/routes_plugin.go:18
http:GET:/v1/plugins/builtin@internal/api/routes_plugin.go:16
http:GET:/v1/plugins/oauth/callback@internal/api/routes_plugin.go:34
http:GET:/v1/plugins/{name}/oauth/status@internal/api/routes_plugin.go:29
http:GET:/v1/search@internal/api/routes_public.go:27
http:GET:/v1/session-map/projects/{id}/changes@internal/api/routes_conversation.go:101
http:GET:/v1/session-map/projects/{id}/checkpoint-health@internal/api/routes_conversation.go:127
http:GET:/v1/session-map/projects/{id}/checkpoint-settings@internal/api/routes_conversation.go:130
http:GET:/v1/session-map/projects/{id}/checkpoints@internal/api/routes_conversation.go:122
http:GET:/v1/session-map/projects/{id}/commit@internal/api/routes_conversation.go:119
http:GET:/v1/session-map/projects/{id}/device-write@internal/api/routes_conversation.go:77
http:GET:/v1/session-map/projects/{id}/file/raw@internal/api/routes_conversation.go:98
http:GET:/v1/session-map/projects/{id}/git-log@internal/api/routes_conversation.go:118
http:GET:/v1/session-map/projects/{id}/git/branches@internal/api/routes_conversation.go:113
http:GET:/v1/session-map/projects/{id}/git/pr@internal/api/project_pr.go:57
http:GET:/v1/session-map/projects/{id}/git/remotes@internal/api/project_git_push.go:68
http:GET:/v1/session-map/projects/{id}/isolation@internal/api/isolation_settings.go:392
http:GET:/v1/session-map/projects/{id}/sessions@internal/api/routes_conversation.go:83
http:GET:/v1/session-map/projects/{id}/shadow/diff@internal/api/isolation_settings.go:398
http:GET:/v1/session-map/projects/{id}/shadow@internal/api/isolation_settings.go:397
http:GET:/v1/session-map/projects/{id}/timeline@internal/api/routes_conversation.go:126
http:GET:/v1/session-map/projects/{id}/vcs@internal/api/routes_conversation.go:134
http:GET:/v1/session-map/projects@internal/api/routes_conversation.go:73
http:GET:/v1/session-map/sessions/{sid}/project@internal/api/routes_conversation.go:139
http:GET:/v1/session-map/unassigned-sessions@internal/api/routes_conversation.go:137
http:GET:/v1/session-map/workspaces/{id}@internal/api/routes_conversation.go:67
http:GET:/v1/session-map/workspaces@internal/api/routes_conversation.go:65
http:GET:/v1/sessions/{id}/isolation@internal/api/isolation_settings.go:394
http:GET:/v1/sessions/{session_id}/metrics@internal/api/gateway_router.go:460
http:GET:/v1/sessions/{session_id}/runtime@internal/api/gateway_router.go:458
http:GET:/v1/share/{id}@internal/api/routes_public.go:32
http:GET:/v1/shares@internal/api/routes_conversation.go:141
http:GET:/v1/skills/discover@internal/api/skill_handler.go:35
http:GET:/v1/subagent/runs/{run_id}/events@internal/api/routes_system.go:90
http:GET:/v1/subagent/runs/{run_id}@internal/api/routes_system.go:89
http:GET:/v1/subagent/runs@internal/api/routes_system.go:88
http:GET:/v1/superagent/segment/{session_id}@internal/api/routes_superagent.go:538
http:GET:/v1/superagent/settings@internal/api/routes_superagent.go:529
http:GET:/v1/superagent/status@internal/api/routes_superagent.go:532
http:GET:/v1/superagent/takeovers@internal/api/routes_superagent.go:525
http:GET:/v1/system/browser-status@internal/api/routes_system.go:39
http:GET:/v1/system/components@internal/api/degraded_handler.go:179
http:GET:/v1/system/components@internal/api/routes_system.go:37
http:GET:/v1/system/pulse@internal/api/isolation_settings.go:390
http:GET:/v1/system/spans@internal/api/routes_system.go:42
http:GET:/v1/system/traces@internal/api/routes_system.go:43
http:GET:/v1/system/workspace-isolation/shadows@internal/api/isolation_settings.go:413
http:GET:/v1/system/workspace-isolation@internal/api/isolation_settings.go:385
http:GET:/v1/tools@internal/api/routes_system.go:27
http:GET:/v1/traces/{trace_id}/graph@internal/api/routes_system.go:55
http:GET:/v1/traces/{trace_id}@internal/api/routes_system.go:53
http:GET:/v1/traces@internal/api/routes_system.go:52
http:GET:/v1/uploads/{id}@internal/api/uploads.go:693
http:GET:/v1/usage/budget@internal/api/routes_system.go:41
http:GET:/v1/zcode-plugins@internal/api/zcode_plugins_handler.go:25
http:PATCH:/v1/conversations/{id}/collaboration/members/{uid}@internal/api/collab_handler.go:45
http:PATCH:/v1/git/credentials/{id}@internal/api/git_credentials.go:122
http:PATCH:/v1/im/connections/{id}@internal/api/im_handler.go:61
http:PATCH:/v1/session-map/projects/{id}@internal/api/routes_conversation.go:75
http:POST:/v1/admin/api-keys@internal/api/admin.go:133
http:POST:/v1/admin/api-keys@internal/api/routes_admin.go:193
http:POST:/v1/admin/billing/backfill-provider@internal/api/routes_admin.go:96
http:POST:/v1/admin/billing/model-prices/import@internal/api/routes_admin.go:94
http:POST:/v1/admin/checkpoints/gc@internal/api/routes_admin.go:102
http:POST:/v1/admin/components/{id}/{action}@internal/api/degraded_handler.go:212
http:POST:/v1/admin/components/{id}/{action}@internal/api/routes_system.go:73
http:POST:/v1/admin/database/optimize/{action}@internal/api/admin_ops.go:28
http:POST:/v1/admin/database/optimize/{action}@internal/api/routes_admin.go:145
http:POST:/v1/admin/database/query@internal/api/admin_ops.go:27
http:POST:/v1/admin/database/query@internal/api/routes_admin.go:144
http:POST:/v1/admin/deps/install@internal/api/deps_admin.go:649
http:POST:/v1/admin/deps/snapshots/{id}/restore@internal/api/deps_admin.go:652
http:POST:/v1/admin/deps/snapshots@internal/api/deps_admin.go:651
http:POST:/v1/admin/deps/uninstall@internal/api/deps_admin.go:650
http:POST:/v1/admin/gateway/reset-breaker@internal/api/admin.go:127
http:POST:/v1/admin/gateway/reset-breaker@internal/api/routes_admin.go:189
http:POST:/v1/admin/kms/rotate@internal/api/routes_admin.go:204
http:POST:/v1/admin/knowledge/test@internal/api/admin.go:151
http:POST:/v1/admin/knowledge/test@internal/api/routes_admin.go:239
http:POST:/v1/admin/log-level@internal/api/routes_system.go:45
http:POST:/v1/admin/mail/test@internal/api/admin.go:114
http:POST:/v1/admin/mail/test@internal/api/routes_admin.go:64
http:POST:/v1/admin/maintenance@internal/api/admin.go:89
http:POST:/v1/admin/maintenance@internal/api/routes_admin.go:99
http:POST:/v1/admin/models@internal/api/admin_ops.go:36
http:POST:/v1/admin/models@internal/api/routes_admin.go:215
http:POST:/v1/admin/personas/{id}/default@internal/api/admin.go:77
http:POST:/v1/admin/personas/{id}/default@internal/api/routes_admin.go:119
http:POST:/v1/admin/personas@internal/api/admin.go:74
http:POST:/v1/admin/personas@internal/api/routes_admin.go:116
http:POST:/v1/admin/queue/flush@internal/api/admin.go:99
http:POST:/v1/admin/queue/flush@internal/api/routes_admin.go:149
http:POST:/v1/admin/queue/pause@internal/api/admin.go:100
http:POST:/v1/admin/queue/pause@internal/api/routes_admin.go:150
http:POST:/v1/admin/redis/flush-all@internal/api/admin_ops.go:32
http:POST:/v1/admin/redis/flush-all@internal/api/routes_admin.go:134
http:POST:/v1/admin/redis/test@internal/api/admin.go:95
http:POST:/v1/admin/redis/test@internal/api/routes_admin.go:129
http:POST:/v1/admin/retention/preview@internal/api/routes_admin.go:181
http:POST:/v1/admin/retention/run@internal/api/admin.go:122
http:POST:/v1/admin/retention/run@internal/api/routes_admin.go:177
http:POST:/v1/admin/storage/test@internal/api/admin.go:92
http:POST:/v1/admin/storage/test@internal/api/routes_admin.go:124
http:POST:/v1/admin/users/{id}/disable@internal/api/admin.go:63
http:POST:/v1/admin/users/{id}/disable@internal/api/routes_admin.go:53
http:POST:/v1/admin/users/{id}/enable@internal/api/admin.go:66
http:POST:/v1/admin/users/{id}/enable@internal/api/routes_admin.go:54
http:POST:/v1/admin/users/{id}/force-logout@internal/api/admin.go:69
http:POST:/v1/admin/users/{id}/force-logout@internal/api/routes_admin.go:55
http:POST:/v1/admin/users/{id}/invite@internal/api/admin.go:62
http:POST:/v1/admin/users/{id}/invite@internal/api/routes_admin.go:52
http:POST:/v1/admin/users/{id}/password/reset@internal/api/admin.go:61
http:POST:/v1/admin/users/{id}/password/reset@internal/api/routes_admin.go:50
http:POST:/v1/admin/users@internal/api/admin.go:57
http:POST:/v1/admin/users@internal/api/routes_admin.go:47
http:POST:/v1/agent/answer@internal/api/routes_agent.go:58
http:POST:/v1/agent/interactions/{interaction_id}/resolve@internal/api/routes_agent.go:94
http:POST:/v1/agent/interrupt@internal/api/routes_agent.go:61
http:POST:/v1/agent/refine@internal/api/routes_agent.go:81
http:POST:/v1/agent/sessions/{session_id}/recover@internal/api/routes_agent.go:70
http:POST:/v1/agent/steer@internal/api/routes_agent.go:65
http:POST:/v1/agents/dispatch@internal/api/gateway_router.go:477
http:POST:/v1/audio/transcribe@internal/api/gateway_router.go:432
http:POST:/v1/auth/invite/accept@internal/api/routes_auth.go:18
http:POST:/v1/auth/refresh@internal/api/routes_auth.go:16
http:POST:/v1/auth/register@internal/api/routes_auth.go:15
http:POST:/v1/billing/backfill-provider@internal/api/gateway_router.go:470
http:POST:/v1/billing/prices/sync@internal/api/routes_system.go:48
http:POST:/v1/capabilities/search@internal/api/routes_proxy.go:379
http:POST:/v1/chat/completions@internal/api/openai_compat.go:454
http:POST:/v1/checkpoints/{cid}/diff@internal/api/routes_proxy.go:420
http:POST:/v1/checkpoints/{cid}/index@internal/api/routes_proxy.go:424
http:POST:/v1/checkpoints/{cid}/preflight@internal/api/routes_proxy.go:415
http:POST:/v1/checkpoints/{cid}/restore@internal/api/routes_proxy.go:414
http:POST:/v1/conversations/{id}/branch/retry@internal/api/gateway_router.go:398
http:POST:/v1/conversations/{id}/branch@internal/api/gateway_router.go:395
http:POST:/v1/conversations/{id}/collaboration/members@internal/api/collab_handler.go:44
http:POST:/v1/conversations/{id}/collaboration/presence@internal/api/collab_handler.go:48
http:POST:/v1/conversations/{id}/fork@internal/api/gateway_router.go:392
http:POST:/v1/conversations/{id}/plan/{plan_id}/decide@internal/api/routes_conversation.go:53
http:POST:/v1/conversations/{id}/plan@internal/api/routes_conversation.go:50
http:POST:/v1/conversations/{id}/rewind@internal/api/routes_conversation.go:29
http:POST:/v1/conversations/{id}/share@internal/api/routes_conversation.go:59
http:POST:/v1/desktop/infer@internal/api/routes_desktop.go:26
http:POST:/v1/device-browser/@internal/api/routes_public.go:55
http:POST:/v1/git/credentials/{id}/rotate@internal/api/git_credentials.go:123
http:POST:/v1/git/credentials@internal/api/git_credentials.go:121
http:POST:/v1/im/connections/{id}/bind-code@internal/api/im_handler.go:64
http:POST:/v1/im/connections/{id}/rotate@internal/api/im_handler.go:63
http:POST:/v1/im/connections/{id}/test@internal/api/im_handler.go:66
http:POST:/v1/im/connections/{id}/unbind@internal/api/im_handler.go:65
http:POST:/v1/im/connections@internal/api/im_handler.go:60
http:POST:/v1/im/feishu/registration/poll@internal/api/im_handler.go:73
http:POST:/v1/im/feishu/registration/start@internal/api/im_handler.go:72
http:POST:/v1/im/weixin/login/poll@internal/api/im_handler.go:70
http:POST:/v1/im/weixin/login/start@internal/api/im_handler.go:69
http:POST:/v1/internal/audit/exec@internal/api/routes_public.go:88
http:POST:/v1/internal/checkpoints@internal/api/routes_public.go:93
http:POST:/v1/internal/db/batch-execute@internal/api/routes_public.go:104
http:POST:/v1/internal/db/execute@internal/api/routes_public.go:103
http:POST:/v1/internal/db/query@internal/api/routes_public.go:102
http:POST:/v1/internal/media/assets@internal/api/routes_public.go:117
http:POST:/v1/internal/projects/{id}/git/commit-push@internal/api/gateway_router.go:424
http:POST:/v1/internal/redis/del@internal/api/routes_public.go:111
http:POST:/v1/internal/redis/get@internal/api/routes_public.go:109
http:POST:/v1/internal/redis/set@internal/api/routes_public.go:110
http:POST:/v1/internal/storage/delete@internal/api/routes_public.go:128
http:POST:/v1/internal/storage/write@internal/api/routes_public.go:126
http:POST:/v1/internal/tool-authorize@internal/api/routes_public.go:84
http:POST:/v1/internal/usage-events@internal/api/routes_public.go:99
http:POST:/v1/jobs/{job_id}/kill@internal/api/routes_agent.go:108
http:POST:/v1/kb/settings/verify@internal/api/routes_proxy.go:269
http:POST:/v1/market/install/{source}/{kind}/{id}/disable@internal/api/market_install.go:233
http:POST:/v1/market/install/{source}/{kind}/{id}/enable@internal/api/market_install.go:232
http:POST:/v1/market/sources@internal/api/market_handler.go:40
http:POST:/v1/media/batch-delete@internal/api/routes_media.go:26
http:POST:/v1/media/complete@internal/api/routes_media.go:25
http:POST:/v1/media/presign@internal/api/routes_media.go:24
http:POST:/v1/media/upload@internal/api/routes_media.go:23
http:POST:/v1/memory/conflicts/{conflict_id}/resolve@internal/api/routes_proxy.go:405
http:POST:/v1/memory/profile/clear@internal/api/routes_proxy.go:399
http:POST:/v1/memory/profile/{id}/scope@internal/api/routes_proxy.go:398
http:POST:/v1/memory/profile@internal/api/routes_proxy.go:393
http:POST:/v1/onboarding/step@internal/api/onboarding_handler.go:67
http:POST:/v1/plugins/{name}/approve@internal/api/routes_plugin.go:20
http:POST:/v1/plugins/{name}/install@internal/api/routes_plugin.go:21
http:POST:/v1/plugins/{name}/oauth/begin@internal/api/routes_plugin.go:28
http:POST:/v1/quick-execute@internal/api/routes_proxy.go:357
http:POST:/v1/session-map/projects/{id}/device-write@internal/api/routes_conversation.go:78
http:POST:/v1/session-map/projects/{id}/git/branch@internal/api/routes_conversation.go:114
http:POST:/v1/session-map/projects/{id}/git/commit-message@internal/api/routes_conversation.go:109
http:POST:/v1/session-map/projects/{id}/git/commit@internal/api/routes_conversation.go:107
http:POST:/v1/session-map/projects/{id}/git/discard@internal/api/routes_conversation.go:111
http:POST:/v1/session-map/projects/{id}/git/pr/status@internal/api/project_pr.go:61
http:POST:/v1/session-map/projects/{id}/git/pr@internal/api/project_pr.go:59
http:POST:/v1/session-map/projects/{id}/git/push@internal/api/project_git_push.go:70
http:POST:/v1/session-map/projects/{id}/git/stage@internal/api/routes_conversation.go:104
http:POST:/v1/session-map/projects/{id}/git/unstage@internal/api/routes_conversation.go:105
http:POST:/v1/session-map/projects/{id}/shadow/apply@internal/api/isolation_settings.go:399
http:POST:/v1/session-map/projects/{id}/shadow/discard@internal/api/isolation_settings.go:402
http:POST:/v1/session-map/projects/{id}/shadow/materialize@internal/api/isolation_settings.go:408
http:POST:/v1/session-map/projects/{id}/shadow/migrate/abort@internal/api/isolation_settings.go:406
http:POST:/v1/session-map/projects/{id}/shadow/migrate@internal/api/isolation_settings.go:405
http:POST:/v1/session-map/projects/{id}/shadow/rebuild@internal/api/isolation_settings.go:403
http:POST:/v1/session-map/projects/{id}/shadow/sync@internal/api/isolation_settings.go:401
http:POST:/v1/session-map/projects/{id}/vcs/init@internal/api/routes_conversation.go:135
http:POST:/v1/session-map/projects@internal/api/routes_conversation.go:74
http:POST:/v1/session-map/workspaces/{id}/fork-node@internal/api/routes_conversation.go:70
http:POST:/v1/session-map/workspaces@internal/api/routes_conversation.go:66
http:POST:/v1/sessions/{session_id}/subagents@internal/api/routes_system.go:102
http:POST:/v1/skills/generate@internal/api/skill_handler.go:33
http:POST:/v1/skills/install@internal/api/skill_handler.go:32
http:POST:/v1/skills/{name}/register@internal/api/skill_handler.go:41
http:POST:/v1/skills/{name}/run@internal/api/skill_handler.go:38
http:POST:/v1/skills/{name}/upgrade@internal/api/skill_handler.go:45
http:POST:/v1/subagent/runs/{run_id}/cancel@internal/api/routes_system.go:93
http:POST:/v1/subagent/runs/{run_id}/rerun@internal/api/routes_system.go:97
http:POST:/v1/subagent/runs/{run_id}/steer@internal/api/routes_system.go:100
http:POST:/v1/subagent/sessions/{session_id}/cancel@internal/api/routes_system.go:94
http:POST:/v1/superagent/interrupt@internal/api/routes_superagent.go:544
http:POST:/v1/superagent/presence@internal/api/routes_superagent.go:535
http:POST:/v1/superagent/takeovers@internal/api/routes_superagent.go:526
http:POST:/v1/system/workspace-isolation/shadow-config@internal/api/isolation_settings.go:410
http:POST:/v1/system/workspace-isolation/shadows/sweep@internal/api/isolation_settings.go:414
http:POST:/v1/uploads/{id}/complete@internal/api/uploads.go:694
http:POST:/v1/uploads@internal/api/uploads.go:690
http:PUT:/v1/admin/api-keys/{id}/weight@internal/api/routes_admin.go:197
http:PUT:/v1/admin/api-keys/{id}@internal/api/admin.go:134
http:PUT:/v1/admin/api-keys/{id}@internal/api/routes_admin.go:194
http:PUT:/v1/admin/components/{id}/config@internal/api/degraded_handler.go:214
http:PUT:/v1/admin/components/{id}/config@internal/api/routes_system.go:75
http:PUT:/v1/admin/knowledge@internal/api/admin.go:149
http:PUT:/v1/admin/knowledge@internal/api/routes_admin.go:237
http:PUT:/v1/admin/mail@internal/api/admin.go:113
http:PUT:/v1/admin/mail@internal/api/routes_admin.go:63
http:PUT:/v1/admin/model-prices/{model}@internal/api/routes_admin.go:91
http:PUT:/v1/admin/models/batch@internal/api/admin_ops.go:39
http:PUT:/v1/admin/models/batch@internal/api/routes_admin.go:218
http:PUT:/v1/admin/models/{id}@internal/api/admin_ops.go:40
http:PUT:/v1/admin/models/{id}@internal/api/routes_admin.go:219
http:PUT:/v1/admin/personas/{id}@internal/api/admin.go:75
http:PUT:/v1/admin/personas/{id}@internal/api/routes_admin.go:117
http:PUT:/v1/admin/plugin-allowlist@internal/api/routes_admin.go:245
http:PUT:/v1/admin/redis@internal/api/admin.go:94
http:PUT:/v1/admin/redis@internal/api/routes_admin.go:128
http:PUT:/v1/admin/service@internal/api/admin.go:144
http:PUT:/v1/admin/service@internal/api/routes_admin.go:232
http:PUT:/v1/admin/storage@internal/api/admin.go:91
http:PUT:/v1/admin/storage@internal/api/routes_admin.go:123
http:PUT:/v1/agents/{id}/visibility@internal/api/gateway_router.go:445
http:PUT:/v1/conversations/{id}/collaboration@internal/api/collab_handler.go:43
http:PUT:/v1/im/connections/{id}/profile@internal/api/im_profile.go:15
http:PUT:/v1/kb/settings@internal/api/routes_proxy.go:268
http:PUT:/v1/kb/{id}/status@internal/api/routes_proxy.go:303
http:PUT:/v1/kb/{id}/visibility@internal/api/routes_proxy.go:299
http:PUT:/v1/media/{id}@internal/api/routes_media.go:28
http:PUT:/v1/memory/profile@internal/api/routes_proxy.go:394
http:PUT:/v1/plugins/authorization@internal/api/routes_plugin.go:19
http:PUT:/v1/plugins/{name}@internal/api/routes_plugin.go:22
http:PUT:/v1/session-map/projects/{id}/checkpoint-settings@internal/api/routes_conversation.go:131
http:PUT:/v1/session-map/projects/{id}/isolation@internal/api/isolation_settings.go:393
http:PUT:/v1/session-map/projects/{id}/sessions/{sid}@internal/api/routes_conversation.go:84
http:PUT:/v1/session-map/workspaces/{id}@internal/api/routes_conversation.go:68
http:PUT:/v1/sessions/{id}/isolation@internal/api/isolation_settings.go:395
http:PUT:/v1/sessions/{session_id}/composition@internal/api/routes_proxy.go:373
http:PUT:/v1/sessions/{session_id}/runtime@internal/api/gateway_router.go:459
http:PUT:/v1/superagent/settings@internal/api/routes_superagent.go:530
http:PUT:/v1/superagent/takeovers/{id}@internal/api/routes_superagent.go:527
http:PUT:/v1/system/workspace-isolation@internal/api/isolation_settings.go:386
http:PUT:/v1/uploads/{id}/chunks/{index}@internal/api/uploads.go:692
```

</details>

### 6.2 Desktop IPC pending（47 条）

```text
ipc:desktop:browser-view-attach
ipc:desktop:browser-view-back
ipc:desktop:browser-view-close-tab
ipc:desktop:browser-view-create-tab
ipc:desktop:browser-view-detach
ipc:desktop:browser-view-forward
ipc:desktop:browser-view-get-state
ipc:desktop:browser-view-list-tabs
ipc:desktop:browser-view-navigate
ipc:desktop:browser-view-network-policy
ipc:desktop:browser-view-reload
ipc:desktop:browser-view-set-bounds
ipc:desktop:browser-view-set-visible
ipc:desktop:browser-view-state
ipc:desktop:browser-view-status
ipc:desktop:browser-view-switch-tab
ipc:desktop:copy-text
ipc:desktop:get-app-info
ipc:desktop:get-engine-env-settings
ipc:desktop:get-hello-availability
ipc:desktop:get-model-config
ipc:desktop:get-os-account
ipc:desktop:grant-project-root
ipc:desktop:install-mount-dep
ipc:desktop:mount-deps-status
ipc:desktop:open-path
ipc:desktop:open-setup
ipc:desktop:pick-directory
ipc:desktop:pick-document
ipc:desktop:project-roots
ipc:desktop:relaunch-app
ipc:desktop:restart
ipc:desktop:restart-component
ipc:desktop:restart-local-backend
ipc:desktop:revoke-project-root
ipc:desktop:runtime-stage
ipc:desktop:save-engine-env-settings
ipc:desktop:save-model-config
ipc:desktop:set-api-url
ipc:desktop:set-global-shortcut
ipc:desktop:shell-graphics
ipc:desktop:shell-process-memory
ipc:desktop:test-api-url
ipc:desktop:verify-lock-password
ipc:desktop:voice-listen
ipc:desktop:voice-status
ipc:desktop:wipe-local-data
```

### 6.3 静态工具 pending（55 条）

```text
tool:memory/recall
tool:memory/remember
tool:memory/forget
tool:memory/memory_search
tool:skills/skill_list
tool:skills/skill_run
tool:skills/skill_install
tool:skills/skill_generate
tool:skills/skill_discover
tool:web/web_search
tool:fs_read/outline_file
tool:fs_read/glob_files
tool:fs_read/read_image
tool:fs_read/read_archive
tool:fs_write/replace_in_files
tool:fs_write/delete_file
tool:shell/persistent_shell
tool:code_exec/run_code
tool:delegation/subagent
tool:delegation/list_subagent_runs
tool:delegation/read_subagent_result
tool:delegation/rerun_subagent
tool:delegation/resume_subagent
tool:browser/browser_navigate
tool:browser/browser_click
tool:browser/browser_type
tool:browser/browser_read
tool:browser/browser_screenshot
tool:browser/browser_scroll
tool:browser/browser_get_state
tool:browser/browser_tab_list
tool:browser/browser_tab_create
tool:browser/browser_tab_switch
tool:browser/browser_tab_close
tool:media/media_create
tool:media/image_generate
tool:media/vision_analyze
tool:media/video_analyze
tool:media/speech_to_text
tool:media/text_to_speech
tool:media/file_analyzer
tool:kb/kb_list
tool:kb/kb_search
tool:pm/prd_generate
tool:pm/tech_design
tool:pm/task_decompose
tool:pm/requirement_validate
tool:lsp/lsp_definition
tool:lsp/lsp_diagnostics
tool:planning/compact_conversation
tool:capability/use_capability
tool:capability/tool_search
tool:utilities/best_of_n
tool:utilities/ask_user
tool:utilities/read_tool_result
```

### 6.4 页面 pending（14 条）

```text
view:ChangePasswordView
view:InviteAcceptView
view:KnowledgeSettingsView
view:PricesView
view:ShareView
admin:AdminMonitor
admin:AdminPersonas
admin:AdminShares
admin:AdminDataStores
admin:AdminDiagnostics
admin:AdminService
admin:AdminKnowledgeConfig
admin:AdminMarketSources
admin:AdminDeps
```

## 7. 维护方式

- 只改 `contracts/parity/*.json` 中 item 的 `status`/`disposition`/`rust_counterpart`/`implementation`/`tests`/`notes`
  ，然后运行 `python scripts/check_parity.py`。脚本会核对 id 集合、冻结计数、状态与证据，并输出按工作包的未关闭数量。
- 任何 done 必须是**可审阅的实现 + 真实测试 + 产品调用链**；新功能若只落地在后端、只嵌在别的页面、或路径/参数/返回语义不同，应写
  partial 并在 `notes` 说明缺口，不能为了降低未关闭数而升级。
- 旧的 pending 条目在本轮仍保留：它们没有可指认的等价实现和测试；新增功能未覆盖的旧路由（团队、IM、SessionMap
  其余部分、BrowserView、旧插件安装/OAuth、Admin 其他分区、Welcome/Share 页面等）继续按原工作包跟踪。
