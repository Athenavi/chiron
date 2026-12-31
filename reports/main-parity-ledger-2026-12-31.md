# main → gpui-kit 追平台账（P0-0 parity 控制面，2026-12-31）

> **目的**：把“追平 main”从口号变成一份可机器校验、可逐条追踪、不能伪造 done 的合同台账。
>
> **冻结口径**：旧侧 = `main` `614145f8a2`（2026-12-29）；Rust 侧状态 = `gpui-kit` HEAD `6ea7b6e7eb`（2026-12-31）。并行 agent 的未提交工作树改动 **不计** 为 done/partial。
>
> **本交付写入范围**：新增 `contracts/parity/**`、`rust/crates/chiron-contract/tests/parity.rs`、`scripts/check_parity.py`、本报告；追加 `.github/workflows/rust.yml` 的 parity 步骤。未改业务代码、其他 contracts、docs 与版本号；未 `git commit`。

## 0. 摘要

- 四类冻结源合计 **699** 条：522 条旧 HTTP 路由 + 65 个 Desktop IPC + 74 个静态工具 + 38 个页面路由（25 个顶层 Vue view + 13 个 Admin 命名路由）。
- 状态：**12 done（等价）**、**87 partial（替代/部分）**、**600 pending（未做）**、**0 retired**；未关闭（partial + pending）= **687**。
- HTTP：522 条 = 12 done + 59 partial + 451 pending；**515 是旧注册键 `(method, mount, path)` 的唯一数**。按最终 URL `(method, path)` 去重只有 **447** 个唯一端点（75 对通过 mount 与显式注册重复）。详见 §1.1，脚本与 Rust 测试同时校验三个数字。
- IPC 65：0 done / 4 partial / 61 pending；Tools 74：0 done / 6 partial / 68 pending；Pages 38：0 done / 18 partial / 20 pending。
- 没有把“只有库/只有 README/只有单测/只有页面模块但未接入”的条目写成 done。`done` 只落在有真实产品接线与测试的 11 个 HTTP method+path 键上（12 条旧注册）。
- 校验：`python scripts/check_parity.py` 通过；`cargo test -p chiron-contract` 通过（23 个既有单测 + 8 个新增 parity 集成测试，共 31 个）。

## 1. 冻结基线

| 资产 | 旧源（main） | 冻结数量 | 说明 |
| --- | --- | ---: | --- |
| HTTP 路由 | `contracts/http-routes.json`（main 的 Go 路由提取物，未改） | 522 条 | 515 个唯一 `(method, mount, path)` 注册；447 个唯一最终 URL；75 对同 URL 重复注册 |
| Desktop IPC | `contracts/desktop-ipc.json`（main 的 preload 提取物，未改） | 65 个 channel | 37 个 `invoke` + 28 个 channel-only（`method: null`） |
| 静态工具 | `main:python-engine/app/tools/groups.py` → `contracts/parity/sources/tools.json` | 18 组 / 74 个工具名 | 组与工具逐条冻结；动态 MCP/插件/CUA 工具另计，不在本表 |
| 页面 | `main:frontend-vue/src/views/*.vue` 顶层 + `main:frontend-vue/src/router/index.ts` → `contracts/parity/sources/pages.json` | 25 个顶层 Vue view + 13 个 Admin 命名路由 | 25 个 view 全部来自 main 顶层 `.vue`；13 个 Admin 命名路由全部来自 main router |

- HTTP/IPC 的冻结源就是既有 contracts（本交付未修改它们）。校验脚本每次从这两份源重新推导 id，与台账逐条比对；任何增删都会使检查失败。
- tools/pages 在 main 中没有独立机器契约，因此把源提取为 `contracts/parity/sources/{tools,pages}.json`，台账 id 集合与快照严格一致。
- 冻结提交（供审计）：`main = 614145f8a201e6e72259e595388f1050b86741092660707f6e59ff98dbf25d83`，`gpui-kit HEAD = 6ea7b6e7eb84f094aa67fafed0d9d96652914de74cd7207340dabffa9e55a8e0`。

### 1.1 515 与 447：HTTP 唯一数的真实口径

任务与深度报告使用 **515 个唯一 method+path**。逐行核验 `contracts/http-routes.json` 后，精确事实是：

- **522** 行源记录（台账逐条保留 522 个 item）。
- 按唯一注册键 `(method, mount, path)` 去重 = **515**（源里 7 对完全相同的注册键来自 mount 路由与显式路由并存）。这是“515”的口径。
- 按最终 URL `(method, path)` 去重 = **447**。有 **75** 个 URL 同时存在 mount 注册与显式注册（其中 68 对是 `/v1/admin` 的 mount 路由被显式再注册），所以 522 行只对应 447 个不同 URL。
- 因此台账 `counts.unique_method_path = 515` 沿用报告口径，同时显式写入 `counts.unique_url_endpoints = 447` 与 `counts.duplicate_url_endpoint_pairs = 75`，并在 `count_basis` 写明定义。校验脚本与 Rust parity 测试同时断言 522/515/447/75，避免把 515 误读为 515 个不同 URL。

### 1.2 Rust 侧状态口径（为什么不把在途改动算完成）

- `done/partial` 的实现与测试路径必须真实存在于当前仓库、非空，且测试路径要么在 `tests/` 下，要么文件内含可见的 test 标记（Rust `#[test]`/`#[tokio::test]`/`#[gpui_kit::test]` 等）。
- 状态证据取 gpui-kit HEAD `6ea7b6e`（与深度报告同日）。工作树里其他 agent 的未提交改动（例如 MCP/CUA/device/update 切片）**没有**计入 done/partial；它们合并后由对应 owner 更新台账再验收。
- 台账另外把 `tests` 中内联测试（页面模块、`workspace.rs`、`token_store.rs` 的 `mod tests`）视为验收测试，并在 `notes` 中说明；这比“函数存在”更严格，但仍不等于行为逐字段等价。

## 2. 四态定义与判定规则

| status | disposition | 含义 | 台账要求 |
| --- | --- | --- | --- |
| `done` | `equivalent` | 旧合同条目由 Rust 等价承接，且产品调用链与验收测试真实存在 | `implementation` 与 `tests` 非空；路径存在/非空；实现不是 tests/docs；测试路径有 test 标记；`rust_counterpart` 指向对应实现 |
| `partial` | `alternative` | 已有真实实现与测试，但只能是替代路径、不同方法/形态，或仍有明确能力缺口 | 与 `done` 同样的证据要求；仍计入未关闭 |
| `retired` | `retired` | 产品已书面决定不再提供该旧能力/旧形态 | `retirement.product_decision`、`decided_by`、`decided_at`、`evidence` 四项非空 |
| `pending` | `pending` | 未做（默认）；没有真实等价实现与验收测试 | `implementation`/`tests` 为空，`notes` 必须说明未做 |

- `pending` 不能因为“库里已有模块”改成 done；只能由产品调用链 + 测试证据升级。
- `retired` 不是“先不做”的同义词；本交付没有找到可由产品 owner 引用的具体退役决定，因此 **retired = 0**，不伪造。
- `partial` 不是小型 done：任何未关闭项都会在脚本输出中按工作包计数；`--fail-on-open` 可把未关闭数变成门禁失败（退出码 7）。

## 3. 汇总计数


| 资产 | 冻结条目 | done | partial | retired | pending | 未关闭（partial+pending） |
| --- | --- | --- | --- | --- | --- | --- |
| HTTP | 522 | 12 | 59 | 0 | 451 | 510 |
| Desktop IPC | 65 | 0 | 4 | 0 | 61 | 65 |
| 静态工具 | 74 | 0 | 6 | 0 | 68 | 74 |
| 页面（view + Admin 命名路由，共 38） | 38 | 0 | 18 | 0 | 20 | 38 |
| **合计** | 699 | 12 | 87 | 0 | 600 | 687 |


合计 **699** 条：done 12 / partial 87 / retired 0 / pending 600，未关闭 **687**。

### 3.1 各工作包未关闭数量（脚本逐次输出）


| 工作包 | HTTP | Desktop IPC | 静态工具 | 页面 | 未关闭合计 |
| --- | --- | --- | --- | --- | --- |
| P0-1 | 42 | 0 | 74 | 0 | 116 |
| P0-2 | 16 | 0 | 0 | 1 | 17 |
| P0-3 | 4 | 3 | 0 | 0 | 7 |
| P0-4 | 47 | 0 | 0 | 2 | 49 |
| P0-5A | 1 | 50 | 0 | 0 | 51 |
| P0-5B | 10 | 10 | 0 | 3 | 23 |
| P1 | 335 | 0 | 0 | 32 | 367 |
| P2 | 55 | 2 | 0 | 0 | 57 |


> 表中数字是 **未关闭**（partial + pending），不是该工作包的总条目数；`done`/`retired` 不计入。
>
> 当前脚本输出（本报告生成时）：

```text
Parity ledger: OK
http-routes: items=522 unique_method_path=515 unique_url_endpoints=447 duplicate_url_endpoint_pairs=75
http-routes: items=522 done=12 partial=59 retired=0 pending=451 open=510
desktop-ipc: items=65 done=0 partial=4 retired=0 pending=61 open=65
tools: items=74 done=0 partial=6 retired=0 pending=68 open=74
pages: items=38 done=0 partial=18 retired=0 pending=20 open=38
TOTAL open=687
```

## 4. 已实现（done / 等价）清单

HTTP 共 **12** 条 done（11 个不同 method+path；`GET /v1/admin/users` 在旧契约中有 `admin.go` 与 `routes_admin.go` 两条注册，逐条保留，因此计数是 12 而不是 11）。


| 旧条目 id | Rust 等价路由 | 工作包 | 实现路径 | 验收测试路径 |
| --- | --- | --- | --- | --- |
| http:GET:/v1/admin/users@internal/api/admin.go:56 | GET /v1/admin/users | P1 | rust/crates/chiron-gateway/src/admin.rs | rust/crates/chiron-gateway/tests/admin.rs |
| http:GET:/v1/admin/users@internal/api/routes_admin.go:43 | GET /v1/admin/users | P1 | rust/crates/chiron-gateway/src/admin.rs | rust/crates/chiron-gateway/tests/admin.rs |
| http:GET:/v1/agents@internal/api/gateway_router.go:440 | GET /v1/agents | P0-1 | rust/crates/chiron-gateway/src/agents.rs | rust/crates/chiron-gateway/tests/agents.rs |
| http:POST:/v1/agents@internal/api/gateway_router.go:441 | POST /v1/agents | P0-1 | rust/crates/chiron-gateway/src/agents.rs | rust/crates/chiron-gateway/tests/agents.rs |
| http:DELETE:/v1/agents/{id}@internal/api/gateway_router.go:444 | DELETE /v1/agents/{id} | P0-1 | rust/crates/chiron-gateway/src/agents.rs | rust/crates/chiron-gateway/tests/agents.rs |
| http:GET:/v1/agents/{id}@internal/api/gateway_router.go:442 | GET /v1/agents/{id} | P0-1 | rust/crates/chiron-gateway/src/agents.rs | rust/crates/chiron-gateway/tests/agents.rs |
| http:POST:/v1/auth/password@internal/api/routes_auth.go:37 | POST /v1/auth/password | P0-5B | rust/crates/chiron-gateway/src/auth.rs | rust/crates/chiron-gateway/tests/profile.rs |
| http:GET:/v1/auth/session@internal/api/routes_auth.go:25 | GET /v1/auth/session | P0-5B | rust/crates/chiron-gateway/src/auth.rs | rust/crates/chiron-gateway/tests/gateway.rs |
| http:DELETE:/v1/media/{id}@internal/api/routes_media.go:31 | DELETE /v1/media/{id} | P1 | rust/crates/chiron-gateway/src/media.rs | rust/crates/chiron-gateway/tests/media.rs |
| http:GET:/v1/models@internal/api/gateway_router.go:334 | GET /v1/models | P1 | rust/crates/chiron-gateway/src/models.rs | rust/crates/chiron-gateway/tests/models.rs |
| http:GET:/v1/notifications@internal/api/notifications.go:368 | GET /v1/notifications | P1 | rust/crates/chiron-gateway/src/notifications.rs | rust/crates/chiron-gateway/tests/notifications.rs |
| http:DELETE:/v1/notifications/{id}@internal/api/notifications.go:371 | DELETE /v1/notifications/{id} | P1 | rust/crates/chiron-gateway/src/notifications.rs | rust/crates/chiron-gateway/tests/notifications.rs |


- 判定依据来自深度报告 §4.1 的“已真实接线并可用”清单与对应 gateway 集成测试（auth/session、改密、模型目录、Admin Users、Agents CRUD、应用内通知、媒体删除）。
- **Desktop IPC / 静态工具 / 页面没有 done**：IPC 通道尚未建立原生替代协议；74 个静态工具在 HEAD 只有 5 个受限工作区工具；页面虽已有 14 个模块接入 AppShell，但与旧 Vue 页面仍不等价（见 §5）。把这些标成 done 会制造“页面齐全即可替代 main”的假象，本台账拒绝这样做。

## 5. 在途/已存在但未等价（partial / alternative）清单

共 **87** 条：HTTP 59、IPC 4、静态工具 6、页面 18。每条的 `implementation`、`tests`、`notes` 在 JSON 中逐条保存；下面的表只列映射与归属。`partial` 全部仍计入未关闭。

### 5.1 HTTP partial（59 条）


| 旧条目 id | Rust 替代 / 部分实现 | 工作包 |
| --- | --- | --- |
| http:POST:/cancel@internal/api/routes_agent.go:311 | POST /v1/sessions/{id}/cancel | P0-1 |
| http:GET:/events@internal/api/routes_agent.go:317 | GET /v1/events | P0-4 |
| http:GET:/health@internal/api/routes_public.go:38 | GET /healthz | P1 |
| http:POST:/submit@internal/api/routes_agent.go:301 | POST /v1/sessions/{id}/turns | P0-1 |
| http:GET:/v1/admin/audit-logs@internal/api/admin.go:54 | GET /v1/admin/audit | P1 |
| http:GET:/v1/admin/audit-logs@internal/api/routes_admin.go:68 | GET /v1/admin/audit | P1 |
| http:GET:/v1/admin/llm-providers@internal/api/routes_admin.go:207 | GET /v1/models/providers | P1 |
| http:PUT:/v1/admin/llm-providers/{id}@internal/api/routes_admin.go:208 | PUT /v1/models/providers/{id} | P1 |
| http:GET:/v1/admin/settings@internal/api/admin.go:139 | GET /v1/admin/settings | P1 |
| http:GET:/v1/admin/settings@internal/api/routes_admin.go:225 | GET /v1/admin/settings | P1 |
| http:PUT:/v1/admin/settings@internal/api/admin.go:138 | PUT /v1/admin/settings/{key} | P1 |
| http:PUT:/v1/admin/settings@internal/api/routes_admin.go:226 | PUT /v1/admin/settings/{key} | P1 |
| http:PUT:/v1/admin/users/{id}@internal/api/admin.go:59 | PATCH /v1/admin/users/{id} | P1 |
| http:PUT:/v1/admin/users/{id}@internal/api/routes_admin.go:48 | PATCH /v1/admin/users/{id} | P1 |
| http:POST:/v1/agent/approval@internal/api/routes_agent.go:56 | POST /v1/sessions/{id}/approvals/{tool_call_id} | P0-1 |
| http:POST:/v1/agent/cancel@internal/api/routes_agent.go:312 | POST /v1/sessions/{id}/cancel | P0-1 |
| http:POST:/v1/agent/submit@internal/api/routes_agent.go:303 | POST /v1/sessions/{id}/turns | P0-1 |
| http:PUT:/v1/agents/{id}@internal/api/gateway_router.go:443 | PATCH /v1/agents/{id} | P0-1 |
| http:POST:/v1/agents/{id}/run@internal/api/gateway_router.go:446 | POST /v1/agents/{id}/run | P0-1 |
| http:POST:/v1/auth/login@internal/api/routes_auth.go:14 | POST /v1/auth/session | P0-5B |
| http:POST:/v1/auth/logout@internal/api/routes_auth.go:23 | DELETE /v1/auth/session | P0-5B |
| http:GET:/v1/auth/profile@internal/api/routes_auth.go:32 | GET /v1/auth/session | P0-5B |
| http:PUT:/v1/auth/profile@internal/api/routes_auth.go:33 | PATCH /v1/auth/profile | P0-5B |
| http:POST:/v1/auth/session@internal/api/routes_auth.go:30 | POST /v1/auth/session | P0-5B |
| http:GET:/v1/billing/usage@internal/api/gateway_router.go:464 | GET /v1/usage | P1 |
| http:GET:/v1/chat/sessions/{id}/messages@internal/api/routes_proxy.go:355 | GET /v1/sessions/{id}/messages | P0-4 |
| http:POST:/v1/chat/submit@internal/api/routes_proxy.go:354 | POST /v1/sessions/{id}/turns | P0-4 |
| http:GET:/v1/conversations@internal/api/routes_conversation.go:20 | GET /v1/sessions | P0-4 |
| http:POST:/v1/conversations@internal/api/routes_conversation.go:21 | POST /v1/sessions | P0-4 |
| http:DELETE:/v1/conversations/{id}@internal/api/routes_conversation.go:31 | DELETE /v1/sessions/{id} | P0-4 |
| http:GET:/v1/conversations/{id}@internal/api/routes_conversation.go:22 | GET /v1/sessions/{id} | P0-4 |
| http:PUT:/v1/conversations/{id}@internal/api/routes_conversation.go:30 | PATCH /v1/sessions/{id} | P0-4 |
| http:POST:/v1/device-fs/ticket@internal/api/routes_agent.go:325 | POST /v1/device-fs/ticket | P0-3 |
| http:GET:/v1/events@internal/api/routes_agent.go:318 | GET /v1/events | P0-4 |
| http:GET:/v1/kb@internal/api/routes_proxy.go:263 | GET /v1/knowledge/bases | P1 |
| http:POST:/v1/kb@internal/api/routes_proxy.go:264 | POST /v1/knowledge/bases | P1 |
| http:DELETE:/v1/kb/{id}@internal/api/routes_proxy.go:273 | DELETE /v1/knowledge/bases/{kb_id} | P1 |
| http:GET:/v1/kb/{id}@internal/api/routes_proxy.go:271 | GET /v1/knowledge/bases/{kb_id} | P1 |
| http:PUT:/v1/kb/{id}@internal/api/routes_proxy.go:272 | PATCH /v1/knowledge/bases/{kb_id} | P1 |
| http:GET:/v1/kb/{id}/documents@internal/api/routes_proxy.go:282 | GET /v1/knowledge/bases/{kb_id}/documents | P1 |
| http:POST:/v1/kb/{id}/documents@internal/api/routes_proxy.go:274 | POST /v1/knowledge/bases/{kb_id}/documents | P1 |
| http:GET:/v1/kb/{id}/documents/{doc_id}/preview@internal/api/routes_proxy.go:294 | GET /v1/knowledge/bases/{kb_id}/documents/{doc_id} | P1 |
| http:POST:/v1/kb/{id}/query@internal/api/routes_proxy.go:284 | GET /v1/knowledge/search | P1 |
| http:GET:/v1/market/catalog@internal/api/market_handler.go:32 | GET /v1/market/catalog | P1 |
| http:POST:/v1/market/install@internal/api/market_install.go:229 | POST /v1/market/items/{id}/install | P1 |
| http:GET:/v1/media@internal/api/routes_media.go:19 | GET /v1/media | P1 |
| http:POST:/v1/media@internal/api/routes_media.go:20 | POST /v1/media | P1 |
| http:GET:/v1/media/{id}/download@internal/api/routes_media.go:29 | GET /v1/media/{id}/content | P1 |
| http:DELETE:/v1/notifications@internal/api/notifications.go:372 | POST /v1/notifications/clear-all | P1 |
| http:POST:/v1/notifications/read@internal/api/notifications.go:370 | POST /v1/notifications/{id}/read | P1 |
| http:GET:/v1/notifications/unread@internal/api/notifications.go:369 | GET /v1/notifications | P1 |
| http:GET:/v1/plugins@internal/api/routes_plugin.go:14 | GET /v1/plugins | P0-2 |
| http:GET:/v1/skills@internal/api/skill_handler.go:30 | GET /v1/skills | P1 |
| http:GET:/v1/skills/@internal/api/skill_handler.go:31 | GET /v1/skills | P1 |
| http:DELETE:/v1/skills/{name}@internal/api/skill_handler.go:34 | DELETE /v1/skills/{id} | P1 |
| http:PUT:/v1/skills/{name}@internal/api/skill_handler.go:37 | PATCH /v1/skills/{id} | P1 |
| http:PATCH:/v1/skills/{name}/meta@internal/api/skill_handler.go:47 | PATCH /v1/skills/{id} | P1 |
| http:GET:/v1/system/health@internal/api/routes_system.go:34 | GET /healthz | P1 |
| http:GET:/ws/device-fs@internal/api/routes_agent.go:324 | GET /ws/device-fs | P0-3 |


### 5.2 Desktop IPC partial（4 条）


| 旧条目 id | Rust 替代 | 工作包 | 验收测试路径 |
| --- | --- | --- | --- |
| ipc:desktop:clear-token | native DpapiTokenPersistence (token_store.rs) | P0-5B | rust/crates/chiron-desktop/src/token_store.rs |
| ipc:desktop:get-token | native DpapiTokenPersistence (token_store.rs) | P0-5B | rust/crates/chiron-desktop/src/token_store.rs |
| ipc:desktop:save-token | native DpapiTokenPersistence (token_store.rs) | P0-5B | rust/crates/chiron-desktop/src/token_store.rs |
| ipc:desktop:set-mode | config v2 ConnectionSettings.mode (local/remote) | P0-5A | rust/crates/chiron-desktop/src/main.rs |


### 5.3 静态工具 partial（6 条）


| 旧条目 id | Rust 替代工具 | 工作包 | 实现/测试文件（同一文件含内联测试） |
| --- | --- | --- | --- |
| tool:fs_read/read_file | engine workspace tool read_file | P0-1 | rust/crates/chiron-engine/src/workspace.rs |
| tool:fs_read/ls | engine workspace tool list_files | P0-1 | rust/crates/chiron-engine/src/workspace.rs |
| tool:fs_read/grep_files | engine workspace tool search_files | P0-1 | rust/crates/chiron-engine/src/workspace.rs |
| tool:fs_read/search_files | engine workspace tool search_files | P0-1 | rust/crates/chiron-engine/src/workspace.rs |
| tool:fs_write/write_file | engine workspace tool write_file | P0-1 | rust/crates/chiron-engine/src/workspace.rs |
| tool:fs_write/edit_file | engine workspace tool edit_file | P0-1 | rust/crates/chiron-engine/src/workspace.rs |


### 5.4 页面 partial（14 个顶层 view + 4 个 Admin 命名路由 = 18 条）


| 旧条目 id | Rust 页面/接管页面 | 工作包 | 实现路径 | 验收测试路径 |
| --- | --- | --- | --- | --- |
| view:AgentsView | Rust page AgentsView (agents.rs) + AppShell wiring | P1 | rust/crates/chiron-ui/src/pages/agents.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs | rust/crates/chiron-ui/src/pages/agents.rs |
| view:BillingView | Rust page BillingView (billing.rs) + AppShell wiring | P1 | rust/crates/chiron-ui/src/pages/billing.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs | rust/crates/chiron-ui/src/pages/billing.rs |
| view:ChatView | Rust page ChatView (chat.rs) + AppShell wiring | P0-4 | rust/crates/chiron-ui/src/chat.rs<br>rust/crates/chiron-ui/src/shell/chat_view.rs<br>rust/crates/chiron-ui/src/shell/pages.rs | rust/crates/chiron-ui/src/chat.rs |
| view:HomeView | Rust page HomeView (home.rs) + AppShell wiring | P0-4 | rust/crates/chiron-ui/src/pages/home.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs | rust/crates/chiron-ui/src/pages/home.rs |
| view:KnowledgeView | Rust page KnowledgeView (knowledge.rs) + AppShell wiring | P1 | rust/crates/chiron-ui/src/pages/knowledge.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs | rust/crates/chiron-ui/src/pages/knowledge.rs |
| view:LoginView | Rust page LoginView (login.rs) + AppShell wiring | P0-5B | rust/crates/chiron-ui/src/pages/login.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs | rust/crates/chiron-ui/src/pages/login.rs |
| view:MarketView | Rust page MarketView (market.rs) + AppShell wiring | P1 | rust/crates/chiron-ui/src/pages/market.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs | rust/crates/chiron-ui/src/pages/market.rs |
| view:MediaView | Rust page MediaView (media.rs) + AppShell wiring | P1 | rust/crates/chiron-ui/src/pages/media.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs | rust/crates/chiron-ui/src/pages/media.rs |
| view:MemoryView | Rust page MemoryView (memory.rs) + AppShell wiring | P1 | rust/crates/chiron-ui/src/pages/memory.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs | rust/crates/chiron-ui/src/pages/memory.rs |
| view:ModelsView | Rust page ModelsView (models.rs) + AppShell wiring | P1 | rust/crates/chiron-ui/src/pages/models.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs | rust/crates/chiron-ui/src/pages/models.rs |
| view:NotificationsView | Rust page NotificationsView (notifications.rs) + AppShell wiring | P1 | rust/crates/chiron-ui/src/pages/notifications.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs | rust/crates/chiron-ui/src/pages/notifications.rs |
| view:PluginsView | Rust page PluginsView (plugins.rs) + AppShell wiring | P0-2 | rust/crates/chiron-ui/src/pages/plugins.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs | rust/crates/chiron-ui/src/pages/plugins.rs |
| view:ProfileView | Rust page ProfileView (profile.rs) + AppShell wiring | P0-5B | rust/crates/chiron-ui/src/pages/profile.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs | rust/crates/chiron-ui/src/pages/profile.rs |
| view:SkillsView | Rust page SkillsView (skills.rs) + AppShell wiring | P1 | rust/crates/chiron-ui/src/pages/skills.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs | rust/crates/chiron-ui/src/pages/skills.rs |
| admin:AdminProviders | Rust Models page provider management (models.rs); not /admin/providers | P1 | rust/crates/chiron-ui/src/pages/models.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs | rust/crates/chiron-ui/src/pages/models.rs |
| admin:AdminUsers | Rust Admin page Users tab (admin.rs) | P1 | rust/crates/chiron-ui/src/pages/admin.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs | rust/crates/chiron-ui/src/pages/admin.rs |
| admin:AdminAudit | Rust Admin page Audit tab (admin.rs) | P1 | rust/crates/chiron-ui/src/pages/admin.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs | rust/crates/chiron-ui/src/pages/admin.rs |
| admin:AdminSettings | Rust Admin page Settings tab (admin.rs) | P1 | rust/crates/chiron-ui/src/pages/admin.rs<br>rust/crates/chiron-ui/src/shell/page_host.rs<br>rust/crates/chiron-ui/src/shell/pages.rs | rust/crates/chiron-ui/src/pages/admin.rs |


> 页面 partial 的验收测试是页面模块内联 `#[test]`（脚本会检查 test 标记），另有 `shell/page_host.rs`/`shell/pages.rs` 作为 AppShell 接线证据。旧 Vue 的完整交互、边界状态与后端契约并未逐项等价，所以全部保持 partial。

## 6. 未做（pending）清单

共 **600** 条：HTTP 451、IPC 61、静态工具 68、页面 20。`implementation` 与 `tests` 为空；备注说明缺口。完整 item 以 JSON 为准，下面给出分组与全部 id。

### 6.1 HTTP pending（451 条）

按第一段路径分组：


| 域 | pending 条数 |
| --- | --- |
| /v1/admin | 165 |
| /v1/session-map | 56 |
| /v1/internal | 25 |
| /v1/conversations | 19 |
| /v1/im | 15 |
| /v1/memory | 13 |
| /v1/plugins | 12 |
| /v1/kb | 11 |
| /v1/system | 11 |
| /v1/agent | 10 |
| /v1/media | 10 |
| /v1/superagent | 10 |
| /v1/market | 8 |
| /v1/sessions | 7 |
| /v1/subagent | 7 |
| /v1/git | 6 |
| /v1/skills | 6 |
| /v1/billing | 5 |
| /v1/checkpoints | 5 |
| root（/docs/、/media/s/{assetID}、/metrics、/ready、/search） | 5 |
| /v1/agents | 4 |
| /v1/uploads | 4 |
| /v1/api-keys | 3 |
| /v1/auth | 3 |
| /v1/jobs | 3 |
| /v1/traces | 3 |
| /v1/audio | 2 |
| /v1/capabilities | 2 |
| /v1/chat | 2 |
| /v1/onboarding | 2 |
| /v1/activities | 1 |
| /v1/collab | 1 |
| /v1/commands | 1 |
| /v1/compositions | 1 |
| /v1/desktop | 1 |
| /v1/device-browser | 1 |
| /v1/device-cua | 1 |
| /v1/knowledge | 1 |
| /v1/metrics | 1 |
| /v1/personas | 1 |
| /v1/quick-execute | 1 |
| /v1/search | 1 |
| /v1/share | 1 |
| /v1/shares | 1 |
| /v1/tools | 1 |
| /v1/usage | 1 |
| /v1/zcode-plugins | 1 |


<details>
<summary>451 条 HTTP pending 的完整 id（点击展开）</summary>

```text
http:GET:/docs/@internal/api/routes_public.go:43
http:GET:/media/s/{assetID}@internal/api/routes_media.go:39
http:GET:/metrics@internal/api/routes_public.go:40
http:GET:/ready@internal/api/routes_public.go:47
http:GET:/search@internal/api/routes_public.go:26
http:GET:/v1/activities@internal/api/gateway_router.go:403
http:GET:/v1/admin/api-keys@internal/api/admin.go:130
http:GET:/v1/admin/api-keys@internal/api/routes_admin.go:192
http:POST:/v1/admin/api-keys@internal/api/admin.go:133
http:POST:/v1/admin/api-keys@internal/api/routes_admin.go:193
http:DELETE:/v1/admin/api-keys/{id}@internal/api/admin.go:135
http:DELETE:/v1/admin/api-keys/{id}@internal/api/routes_admin.go:198
http:PUT:/v1/admin/api-keys/{id}@internal/api/admin.go:134
http:PUT:/v1/admin/api-keys/{id}@internal/api/routes_admin.go:194
http:PUT:/v1/admin/api-keys/{id}/weight@internal/api/routes_admin.go:197
http:GET:/v1/admin/audit-logs/export.csv@internal/api/admin.go:55
http:GET:/v1/admin/audit-logs/export.csv@internal/api/routes_admin.go:69
http:POST:/v1/admin/billing/backfill-provider@internal/api/routes_admin.go:96
http:POST:/v1/admin/billing/model-prices/import@internal/api/routes_admin.go:94
http:GET:/v1/admin/billing/price-coverage@internal/api/routes_admin.go:83
http:GET:/v1/admin/billing/price-sources@internal/api/routes_admin.go:87
http:GET:/v1/admin/cache/stats@internal/api/admin.go:103
http:GET:/v1/admin/cache/stats@internal/api/routes_admin.go:162
http:POST:/v1/admin/checkpoints/gc@internal/api/routes_admin.go:102
http:GET:/v1/admin/components@internal/api/degraded_handler.go:210
http:GET:/v1/admin/components@internal/api/routes_system.go:71
http:GET:/v1/admin/components/events@internal/api/degraded_handler.go:211
http:GET:/v1/admin/components/events@internal/api/routes_system.go:72
http:GET:/v1/admin/components/{id}/config@internal/api/degraded_handler.go:213
http:GET:/v1/admin/components/{id}/config@internal/api/routes_system.go:74
http:PUT:/v1/admin/components/{id}/config@internal/api/degraded_handler.go:214
http:PUT:/v1/admin/components/{id}/config@internal/api/routes_system.go:75
http:GET:/v1/admin/components/{id}/logs@internal/api/degraded_handler.go:215
http:GET:/v1/admin/components/{id}/logs@internal/api/routes_system.go:76
http:POST:/v1/admin/components/{id}/{action}@internal/api/degraded_handler.go:212
http:POST:/v1/admin/components/{id}/{action}@internal/api/routes_system.go:73
http:GET:/v1/admin/database/configs@internal/api/admin_ops.go:25
http:GET:/v1/admin/database/configs@internal/api/routes_admin.go:143
http:POST:/v1/admin/database/optimize/{action}@internal/api/admin_ops.go:28
http:POST:/v1/admin/database/optimize/{action}@internal/api/routes_admin.go:145
http:POST:/v1/admin/database/query@internal/api/admin_ops.go:27
http:POST:/v1/admin/database/query@internal/api/routes_admin.go:144
http:GET:/v1/admin/database/status@internal/api/admin_ops.go:26
http:GET:/v1/admin/database/status@internal/api/routes_admin.go:142
http:POST:/v1/admin/deps/install@internal/api/deps_admin.go:649
http:GET:/v1/admin/deps/jobs@internal/api/deps_admin.go:646
http:GET:/v1/admin/deps/jobs/{id}@internal/api/deps_admin.go:647
http:GET:/v1/admin/deps/list@internal/api/deps_admin.go:644
http:GET:/v1/admin/deps/search@internal/api/deps_admin.go:645
http:GET:/v1/admin/deps/snapshots@internal/api/deps_admin.go:648
http:POST:/v1/admin/deps/snapshots@internal/api/deps_admin.go:651
http:POST:/v1/admin/deps/snapshots/{id}/restore@internal/api/deps_admin.go:652
http:POST:/v1/admin/deps/uninstall@internal/api/deps_admin.go:650
http:GET:/v1/admin/diagnostics@internal/api/admin.go:79
http:GET:/v1/admin/diagnostics@internal/api/routes_admin.go:58
http:GET:/v1/admin/diagnostics/extensions@internal/api/admin.go:86
http:GET:/v1/admin/diagnostics/extensions@internal/api/routes_admin.go:76
http:GET:/v1/admin/diagnostics/summary@internal/api/admin.go:82
http:GET:/v1/admin/diagnostics/summary@internal/api/routes_admin.go:73
http:GET:/v1/admin/engines@internal/api/admin.go:110
http:GET:/v1/admin/engines@internal/api/routes_admin.go:60
http:GET:/v1/admin/export@internal/api/admin.go:116
http:GET:/v1/admin/export@internal/api/routes_admin.go:66
http:GET:/v1/admin/gateway/breakers@internal/api/admin.go:126
http:GET:/v1/admin/gateway/breakers@internal/api/routes_admin.go:188
http:POST:/v1/admin/gateway/reset-breaker@internal/api/admin.go:127
http:POST:/v1/admin/gateway/reset-breaker@internal/api/routes_admin.go:189
http:GET:/v1/admin/kb@internal/api/routes_admin.go:103
http:POST:/v1/admin/kms/rotate@internal/api/routes_admin.go:204
http:GET:/v1/admin/kms/status@internal/api/routes_admin.go:203
http:GET:/v1/admin/knowledge@internal/api/admin.go:148
http:GET:/v1/admin/knowledge@internal/api/routes_admin.go:236
http:PUT:/v1/admin/knowledge@internal/api/admin.go:149
http:PUT:/v1/admin/knowledge@internal/api/routes_admin.go:237
http:POST:/v1/admin/knowledge/test@internal/api/admin.go:151
http:POST:/v1/admin/knowledge/test@internal/api/routes_admin.go:239
http:POST:/v1/admin/log-level@internal/api/routes_system.go:45
http:GET:/v1/admin/mail@internal/api/admin.go:112
http:GET:/v1/admin/mail@internal/api/routes_admin.go:62
http:PUT:/v1/admin/mail@internal/api/admin.go:113
http:PUT:/v1/admin/mail@internal/api/routes_admin.go:63
http:POST:/v1/admin/mail/test@internal/api/admin.go:114
http:POST:/v1/admin/mail/test@internal/api/routes_admin.go:64
http:POST:/v1/admin/maintenance@internal/api/admin.go:89
http:POST:/v1/admin/maintenance@internal/api/routes_admin.go:99
http:GET:/v1/admin/metrics@internal/api/admin.go:53
http:GET:/v1/admin/metrics@internal/api/routes_admin.go:42
http:PUT:/v1/admin/model-prices/{model}@internal/api/routes_admin.go:91
http:GET:/v1/admin/models@internal/api/admin_ops.go:35
http:GET:/v1/admin/models@internal/api/routes_admin.go:214
http:POST:/v1/admin/models@internal/api/admin_ops.go:36
http:POST:/v1/admin/models@internal/api/routes_admin.go:215
http:PUT:/v1/admin/models/batch@internal/api/admin_ops.go:39
http:PUT:/v1/admin/models/batch@internal/api/routes_admin.go:218
http:DELETE:/v1/admin/models/{id}@internal/api/admin_ops.go:41
http:DELETE:/v1/admin/models/{id}@internal/api/routes_admin.go:220
http:PUT:/v1/admin/models/{id}@internal/api/admin_ops.go:40
http:PUT:/v1/admin/models/{id}@internal/api/routes_admin.go:219
http:GET:/v1/admin/monitor/history@internal/api/admin.go:118
http:GET:/v1/admin/monitor/history@internal/api/routes_admin.go:171
http:GET:/v1/admin/monitor/overview@internal/api/admin.go:108
http:GET:/v1/admin/monitor/overview@internal/api/routes_admin.go:169
http:GET:/v1/admin/onboarding/funnel@internal/api/admin.go:88
http:GET:/v1/admin/onboarding/funnel@internal/api/routes_admin.go:98
http:GET:/v1/admin/performance@internal/api/admin.go:106
http:GET:/v1/admin/performance@internal/api/routes_admin.go:165
http:GET:/v1/admin/personas@internal/api/admin.go:73
http:GET:/v1/admin/personas@internal/api/routes_admin.go:115
http:POST:/v1/admin/personas@internal/api/admin.go:74
http:POST:/v1/admin/personas@internal/api/routes_admin.go:116
http:DELETE:/v1/admin/personas/{id}@internal/api/admin.go:76
http:DELETE:/v1/admin/personas/{id}@internal/api/routes_admin.go:118
http:PUT:/v1/admin/personas/{id}@internal/api/admin.go:75
http:PUT:/v1/admin/personas/{id}@internal/api/routes_admin.go:117
http:POST:/v1/admin/personas/{id}/default@internal/api/admin.go:77
http:POST:/v1/admin/personas/{id}/default@internal/api/routes_admin.go:119
http:GET:/v1/admin/plugin-allowlist@internal/api/routes_admin.go:244
http:PUT:/v1/admin/plugin-allowlist@internal/api/routes_admin.go:245
http:GET:/v1/admin/queue@internal/api/admin.go:98
http:GET:/v1/admin/queue@internal/api/routes_admin.go:148
http:POST:/v1/admin/queue/flush@internal/api/admin.go:99
http:POST:/v1/admin/queue/flush@internal/api/routes_admin.go:149
http:POST:/v1/admin/queue/pause@internal/api/admin.go:100
http:POST:/v1/admin/queue/pause@internal/api/routes_admin.go:150
http:GET:/v1/admin/redis@internal/api/admin.go:93
http:GET:/v1/admin/redis@internal/api/routes_admin.go:127
http:PUT:/v1/admin/redis@internal/api/admin.go:94
http:PUT:/v1/admin/redis@internal/api/routes_admin.go:128
http:POST:/v1/admin/redis/flush-all@internal/api/admin_ops.go:32
http:POST:/v1/admin/redis/flush-all@internal/api/routes_admin.go:134
http:GET:/v1/admin/redis/slow-log@internal/api/admin_ops.go:31
http:GET:/v1/admin/redis/slow-log@internal/api/routes_admin.go:133
http:POST:/v1/admin/redis/test@internal/api/admin.go:95
http:POST:/v1/admin/redis/test@internal/api/routes_admin.go:129
http:GET:/v1/admin/retention@internal/api/admin.go:121
http:GET:/v1/admin/retention@internal/api/routes_admin.go:176
http:POST:/v1/admin/retention/preview@internal/api/routes_admin.go:181
http:POST:/v1/admin/retention/run@internal/api/admin.go:122
http:POST:/v1/admin/retention/run@internal/api/routes_admin.go:177
http:GET:/v1/admin/service@internal/api/admin.go:143
http:GET:/v1/admin/service@internal/api/routes_admin.go:231
http:PUT:/v1/admin/service@internal/api/admin.go:144
http:PUT:/v1/admin/service@internal/api/routes_admin.go:232
http:DELETE:/v1/admin/shares@internal/api/routes_admin.go:159
http:GET:/v1/admin/shares@internal/api/routes_admin.go:155
http:DELETE:/v1/admin/shares/{id}@internal/api/routes_admin.go:156
http:GET:/v1/admin/storage@internal/api/admin.go:90
http:GET:/v1/admin/storage@internal/api/routes_admin.go:122
http:PUT:/v1/admin/storage@internal/api/admin.go:91
http:PUT:/v1/admin/storage@internal/api/routes_admin.go:123
http:POST:/v1/admin/storage/test@internal/api/admin.go:92
http:POST:/v1/admin/storage/test@internal/api/routes_admin.go:124
http:GET:/v1/admin/system@internal/api/admin.go:70
http:GET:/v1/admin/system@internal/api/routes_admin.go:56
http:GET:/v1/admin/usage/catalog@internal/api/routes_admin.go:79
http:POST:/v1/admin/users@internal/api/admin.go:57
http:POST:/v1/admin/users@internal/api/routes_admin.go:47
http:DELETE:/v1/admin/users/{id}@internal/api/admin.go:60
http:DELETE:/v1/admin/users/{id}@internal/api/routes_admin.go:49
http:GET:/v1/admin/users/{id}@internal/api/admin.go:58
http:GET:/v1/admin/users/{id}@internal/api/routes_admin.go:44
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
http:POST:/v1/agent/answer@internal/api/routes_agent.go:58
http:GET:/v1/agent/interactions@internal/api/routes_agent.go:98
http:GET:/v1/agent/interactions/stream@internal/api/routes_agent.go:100
http:POST:/v1/agent/interactions/{interaction_id}/resolve@internal/api/routes_agent.go:94
http:POST:/v1/agent/interrupt@internal/api/routes_agent.go:61
http:GET:/v1/agent/output-controls@internal/api/routes_agent.go:77
http:POST:/v1/agent/refine@internal/api/routes_agent.go:81
http:GET:/v1/agent/sessions/{session_id}/interactions@internal/api/routes_agent.go:92
http:POST:/v1/agent/sessions/{session_id}/recover@internal/api/routes_agent.go:70
http:POST:/v1/agent/steer@internal/api/routes_agent.go:65
http:POST:/v1/agents/dispatch@internal/api/gateway_router.go:477
http:GET:/v1/agents/sessions@internal/api/gateway_router.go:447
http:GET:/v1/agents/sessions/{id}@internal/api/gateway_router.go:448
http:PUT:/v1/agents/{id}/visibility@internal/api/gateway_router.go:445
http:GET:/v1/api-keys@internal/api/api_keys_handler.go:173
http:POST:/v1/api-keys@internal/api/api_keys_handler.go:174
http:DELETE:/v1/api-keys/{id}@internal/api/api_keys_handler.go:175
http:GET:/v1/audio/availability@internal/api/gateway_router.go:433
http:POST:/v1/audio/transcribe@internal/api/gateway_router.go:432
http:POST:/v1/auth/invite/accept@internal/api/routes_auth.go:18
http:POST:/v1/auth/refresh@internal/api/routes_auth.go:16
http:POST:/v1/auth/register@internal/api/routes_auth.go:15
http:POST:/v1/billing/backfill-provider@internal/api/gateway_router.go:470
http:GET:/v1/billing/prices@internal/api/gateway_router.go:472
http:POST:/v1/billing/prices/sync@internal/api/routes_system.go:48
http:GET:/v1/billing/routing-suggestions@internal/api/gateway_router.go:474
http:GET:/v1/billing/usage/export.csv@internal/api/gateway_router.go:467
http:GET:/v1/capabilities@internal/api/routes_proxy.go:378
http:POST:/v1/capabilities/search@internal/api/routes_proxy.go:379
http:POST:/v1/chat/completions@internal/api/openai_compat.go:454
http:GET:/v1/chat/sessions/{id}/tool-calls/{tcID}/output@internal/api/routes_conversation.go:40
http:POST:/v1/checkpoints/{cid}/diff@internal/api/routes_proxy.go:420
http:POST:/v1/checkpoints/{cid}/index@internal/api/routes_proxy.go:424
http:GET:/v1/checkpoints/{cid}/index-patch/{sha}@internal/api/routes_proxy.go:426
http:POST:/v1/checkpoints/{cid}/preflight@internal/api/routes_proxy.go:415
http:POST:/v1/checkpoints/{cid}/restore@internal/api/routes_proxy.go:414
http:GET:/v1/collab/config@internal/api/collab_handler.go:41
http:GET:/v1/commands@internal/api/zcode_plugins_handler.go:27
http:GET:/v1/compositions@internal/api/routes_proxy.go:367
http:POST:/v1/conversations/{id}/branch@internal/api/gateway_router.go:395
http:POST:/v1/conversations/{id}/branch/retry@internal/api/gateway_router.go:398
http:GET:/v1/conversations/{id}/collaboration@internal/api/collab_handler.go:42
http:PUT:/v1/conversations/{id}/collaboration@internal/api/collab_handler.go:43
http:POST:/v1/conversations/{id}/collaboration/members@internal/api/collab_handler.go:44
http:DELETE:/v1/conversations/{id}/collaboration/members/me@internal/api/collab_handler.go:46
http:DELETE:/v1/conversations/{id}/collaboration/members/{uid}@internal/api/collab_handler.go:47
http:PATCH:/v1/conversations/{id}/collaboration/members/{uid}@internal/api/collab_handler.go:45
http:POST:/v1/conversations/{id}/collaboration/presence@internal/api/collab_handler.go:48
http:POST:/v1/conversations/{id}/fork@internal/api/gateway_router.go:392
http:GET:/v1/conversations/{id}/fork-points@internal/api/routes_conversation.go:26
http:GET:/v1/conversations/{id}/plan@internal/api/routes_conversation.go:49
http:POST:/v1/conversations/{id}/plan@internal/api/routes_conversation.go:50
http:GET:/v1/conversations/{id}/plan/epoch@internal/api/routes_conversation.go:55
http:POST:/v1/conversations/{id}/plan/{plan_id}/decide@internal/api/routes_conversation.go:53
http:POST:/v1/conversations/{id}/rewind@internal/api/routes_conversation.go:29
http:DELETE:/v1/conversations/{id}/share@internal/api/routes_conversation.go:61
http:GET:/v1/conversations/{id}/share@internal/api/routes_conversation.go:60
http:POST:/v1/conversations/{id}/share@internal/api/routes_conversation.go:59
http:POST:/v1/desktop/infer@internal/api/routes_desktop.go:26
http:POST:/v1/device-browser/@internal/api/routes_public.go:55
http:POST:/v1/device-cua/@internal/api/routes_public.go:58
http:GET:/v1/git/credentials@internal/api/git_credentials.go:120
http:POST:/v1/git/credentials@internal/api/git_credentials.go:121
http:GET:/v1/git/credentials/available@internal/api/git_credentials.go:125
http:DELETE:/v1/git/credentials/{id}@internal/api/git_credentials.go:124
http:PATCH:/v1/git/credentials/{id}@internal/api/git_credentials.go:122
http:POST:/v1/git/credentials/{id}/rotate@internal/api/git_credentials.go:123
http:GET:/v1/im/connections@internal/api/im_handler.go:59
http:POST:/v1/im/connections@internal/api/im_handler.go:60
http:DELETE:/v1/im/connections/{id}@internal/api/im_handler.go:62
http:PATCH:/v1/im/connections/{id}@internal/api/im_handler.go:61
http:POST:/v1/im/connections/{id}/bind-code@internal/api/im_handler.go:64
http:GET:/v1/im/connections/{id}/chats@internal/api/im_handler.go:67
http:GET:/v1/im/connections/{id}/profile@internal/api/im_profile.go:14
http:PUT:/v1/im/connections/{id}/profile@internal/api/im_profile.go:15
http:POST:/v1/im/connections/{id}/rotate@internal/api/im_handler.go:63
http:POST:/v1/im/connections/{id}/test@internal/api/im_handler.go:66
http:POST:/v1/im/connections/{id}/unbind@internal/api/im_handler.go:65
http:POST:/v1/im/feishu/registration/poll@internal/api/im_handler.go:73
http:POST:/v1/im/feishu/registration/start@internal/api/im_handler.go:72
http:POST:/v1/im/weixin/login/poll@internal/api/im_handler.go:70
http:POST:/v1/im/weixin/login/start@internal/api/im_handler.go:69
http:GET:/v1/internal/agent-config@internal/api/routes_public.go:74
http:POST:/v1/internal/audit/exec@internal/api/routes_public.go:88
http:POST:/v1/internal/checkpoints@internal/api/routes_public.go:93
http:POST:/v1/internal/db/batch-execute@internal/api/routes_public.go:104
http:POST:/v1/internal/db/execute@internal/api/routes_public.go:103
http:GET:/v1/internal/db/health@internal/api/routes_public.go:105
http:POST:/v1/internal/db/query@internal/api/routes_public.go:102
http:GET:/v1/internal/engine-config@internal/api/routes_public.go:49
http:GET:/v1/internal/knowledge-config@internal/api/routes_public.go:69
http:GET:/v1/internal/knowledge-model@internal/api/routes_public.go:64
http:POST:/v1/internal/media/assets@internal/api/routes_public.go:117
http:GET:/v1/internal/model-routes@internal/api/routes_public.go:79
http:POST:/v1/internal/projects/{id}/git/commit-push@internal/api/gateway_router.go:424
http:GET:/v1/internal/projects/{id}/git/credentials@internal/api/gateway_router.go:422
http:GET:/v1/internal/python/health@internal/api/routes_public.go:107
http:POST:/v1/internal/redis/del@internal/api/routes_public.go:111
http:POST:/v1/internal/redis/get@internal/api/routes_public.go:109
http:GET:/v1/internal/redis/health@internal/api/routes_public.go:112
http:POST:/v1/internal/redis/set@internal/api/routes_public.go:110
http:POST:/v1/internal/storage/delete@internal/api/routes_public.go:128
http:GET:/v1/internal/storage/list@internal/api/routes_public.go:127
http:GET:/v1/internal/storage/read@internal/api/routes_public.go:125
http:POST:/v1/internal/storage/write@internal/api/routes_public.go:126
http:POST:/v1/internal/tool-authorize@internal/api/routes_public.go:84
http:POST:/v1/internal/usage-events@internal/api/routes_public.go:99
http:GET:/v1/jobs@internal/api/routes_agent.go:106
http:GET:/v1/jobs/{job_id}@internal/api/routes_agent.go:107
http:POST:/v1/jobs/{job_id}/kill@internal/api/routes_agent.go:108
http:GET:/v1/kb/admin/list@internal/api/routes_proxy.go:270
http:GET:/v1/kb/settings@internal/api/routes_proxy.go:267
http:PUT:/v1/kb/settings@internal/api/routes_proxy.go:268
http:POST:/v1/kb/settings/verify@internal/api/routes_proxy.go:269
http:POST:/v1/kb/{id}/build@internal/api/routes_proxy.go:283
http:DELETE:/v1/kb/{id}/documents@internal/api/routes_proxy.go:318
http:POST:/v1/kb/{id}/reindex@internal/api/routes_proxy.go:317
http:GET:/v1/kb/{id}/stats@internal/api/routes_proxy.go:311
http:GET:/v1/kb/{id}/status@internal/api/routes_proxy.go:306
http:PUT:/v1/kb/{id}/status@internal/api/routes_proxy.go:303
http:PUT:/v1/kb/{id}/visibility@internal/api/routes_proxy.go:299
http:GET:/v1/knowledge/{id}/stats@internal/api/routes_proxy.go:312
http:GET:/v1/market/install@internal/api/market_install.go:231
http:DELETE:/v1/market/install/{source}/{kind}/{id}@internal/api/market_install.go:230
http:POST:/v1/market/install/{source}/{kind}/{id}/disable@internal/api/market_install.go:233
http:POST:/v1/market/install/{source}/{kind}/{id}/enable@internal/api/market_install.go:232
http:GET:/v1/market/items/{source}/{id}@internal/api/market_handler.go:33
http:GET:/v1/market/sources@internal/api/market_handler.go:39
http:POST:/v1/market/sources@internal/api/market_handler.go:40
http:DELETE:/v1/market/sources/{id}@internal/api/market_handler.go:41
http:POST:/v1/media/batch-delete@internal/api/routes_media.go:26
http:POST:/v1/media/complete@internal/api/routes_media.go:25
http:POST:/v1/media/copy@internal/api/routes_media.go:27
http:GET:/v1/media/folders@internal/api/routes_media.go:22
http:POST:/v1/media/folders@internal/api/routes_media.go:21
http:POST:/v1/media/presign@internal/api/routes_media.go:24
http:POST:/v1/media/upload@internal/api/routes_media.go:23
http:PUT:/v1/media/{id}@internal/api/routes_media.go:28
http:POST:/v1/media/{id}/share@internal/api/routes_media.go:30
http:POST:/v1/media/{id}/sign@internal/api/routes_media.go:38
http:GET:/v1/memory/conflicts@internal/api/routes_proxy.go:404
http:DELETE:/v1/memory/conflicts/{conflict_id}@internal/api/routes_proxy.go:406
http:POST:/v1/memory/conflicts/{conflict_id}/resolve@internal/api/routes_proxy.go:405
http:POST:/v1/memory/organize@internal/api/routes_proxy.go:401
http:GET:/v1/memory/organize/status@internal/api/routes_proxy.go:402
http:GET:/v1/memory/profile@internal/api/routes_proxy.go:392
http:POST:/v1/memory/profile@internal/api/routes_proxy.go:393
http:PUT:/v1/memory/profile@internal/api/routes_proxy.go:394
http:POST:/v1/memory/profile/clear@internal/api/routes_proxy.go:399
http:DELETE:/v1/memory/profile/{id}@internal/api/routes_proxy.go:395
http:POST:/v1/memory/profile/{id}/scope@internal/api/routes_proxy.go:398
http:POST:/v1/memory/search@internal/api/routes_proxy.go:400
http:GET:/v1/memory/summaries@internal/api/routes_proxy.go:403
http:GET:/v1/metrics@internal/api/routes_system.go:44
http:GET:/v1/onboarding@internal/api/onboarding_handler.go:66
http:POST:/v1/onboarding/step@internal/api/onboarding_handler.go:67
http:GET:/v1/personas@internal/api/routes_conversation.go:36
http:GET:/v1/plugins/authorization@internal/api/routes_plugin.go:18
http:PUT:/v1/plugins/authorization@internal/api/routes_plugin.go:19
http:GET:/v1/plugins/builtin@internal/api/routes_plugin.go:16
http:GET:/v1/plugins/oauth/callback@internal/api/routes_plugin.go:34
http:DELETE:/v1/plugins/{name}@internal/api/routes_plugin.go:24
http:PUT:/v1/plugins/{name}@internal/api/routes_plugin.go:22
http:POST:/v1/plugins/{name}/approve@internal/api/routes_plugin.go:20
http:POST:/v1/plugins/{name}/install@internal/api/routes_plugin.go:21
http:DELETE:/v1/plugins/{name}/oauth@internal/api/routes_plugin.go:30
http:POST:/v1/plugins/{name}/oauth/begin@internal/api/routes_plugin.go:28
http:GET:/v1/plugins/{name}/oauth/status@internal/api/routes_plugin.go:29
http:POST:/v1/plugins/{name}/test@internal/api/routes_plugin.go:23
http:POST:/v1/quick-execute@internal/api/routes_proxy.go:357
http:GET:/v1/search@internal/api/routes_public.go:27
http:GET:/v1/session-map/projects@internal/api/routes_conversation.go:73
http:POST:/v1/session-map/projects@internal/api/routes_conversation.go:74
http:DELETE:/v1/session-map/projects/{id}@internal/api/routes_conversation.go:82
http:PATCH:/v1/session-map/projects/{id}@internal/api/routes_conversation.go:75
http:GET:/v1/session-map/projects/{id}/changes@internal/api/routes_conversation.go:101
http:GET:/v1/session-map/projects/{id}/checkpoint-health@internal/api/routes_conversation.go:127
http:GET:/v1/session-map/projects/{id}/checkpoint-settings@internal/api/routes_conversation.go:130
http:PUT:/v1/session-map/projects/{id}/checkpoint-settings@internal/api/routes_conversation.go:131
http:GET:/v1/session-map/projects/{id}/checkpoints@internal/api/routes_conversation.go:122
http:GET:/v1/session-map/projects/{id}/commit@internal/api/routes_conversation.go:119
http:GET:/v1/session-map/projects/{id}/device-write@internal/api/routes_conversation.go:77
http:POST:/v1/session-map/projects/{id}/device-write@internal/api/routes_conversation.go:78
http:GET:/v1/session-map/projects/{id}/diff@internal/api/routes_conversation.go:116
http:GET:/v1/session-map/projects/{id}/file@internal/api/routes_conversation.go:95
http:GET:/v1/session-map/projects/{id}/file/raw@internal/api/routes_conversation.go:98
http:GET:/v1/session-map/projects/{id}/files@internal/api/routes_conversation.go:91
http:GET:/v1/session-map/projects/{id}/files/search@internal/api/routes_conversation.go:94
http:GET:/v1/session-map/projects/{id}/files/search-content@internal/api/routes_conversation.go:97
http:GET:/v1/session-map/projects/{id}/git-log@internal/api/routes_conversation.go:118
http:POST:/v1/session-map/projects/{id}/git/branch@internal/api/routes_conversation.go:114
http:GET:/v1/session-map/projects/{id}/git/branches@internal/api/routes_conversation.go:113
http:POST:/v1/session-map/projects/{id}/git/commit@internal/api/routes_conversation.go:107
http:POST:/v1/session-map/projects/{id}/git/commit-message@internal/api/routes_conversation.go:109
http:POST:/v1/session-map/projects/{id}/git/discard@internal/api/routes_conversation.go:111
http:GET:/v1/session-map/projects/{id}/git/pr@internal/api/project_pr.go:57
http:POST:/v1/session-map/projects/{id}/git/pr@internal/api/project_pr.go:59
http:POST:/v1/session-map/projects/{id}/git/pr/status@internal/api/project_pr.go:61
http:POST:/v1/session-map/projects/{id}/git/push@internal/api/project_git_push.go:70
http:GET:/v1/session-map/projects/{id}/git/remotes@internal/api/project_git_push.go:68
http:POST:/v1/session-map/projects/{id}/git/stage@internal/api/routes_conversation.go:104
http:POST:/v1/session-map/projects/{id}/git/unstage@internal/api/routes_conversation.go:105
http:GET:/v1/session-map/projects/{id}/isolation@internal/api/isolation_settings.go:392
http:PUT:/v1/session-map/projects/{id}/isolation@internal/api/isolation_settings.go:393
http:GET:/v1/session-map/projects/{id}/sessions@internal/api/routes_conversation.go:83
http:DELETE:/v1/session-map/projects/{id}/sessions/{sid}@internal/api/routes_conversation.go:85
http:PUT:/v1/session-map/projects/{id}/sessions/{sid}@internal/api/routes_conversation.go:84
http:GET:/v1/session-map/projects/{id}/shadow@internal/api/isolation_settings.go:397
http:POST:/v1/session-map/projects/{id}/shadow/apply@internal/api/isolation_settings.go:399
http:GET:/v1/session-map/projects/{id}/shadow/diff@internal/api/isolation_settings.go:398
http:POST:/v1/session-map/projects/{id}/shadow/discard@internal/api/isolation_settings.go:402
http:POST:/v1/session-map/projects/{id}/shadow/materialize@internal/api/isolation_settings.go:408
http:POST:/v1/session-map/projects/{id}/shadow/migrate@internal/api/isolation_settings.go:405
http:POST:/v1/session-map/projects/{id}/shadow/migrate/abort@internal/api/isolation_settings.go:406
http:POST:/v1/session-map/projects/{id}/shadow/rebuild@internal/api/isolation_settings.go:403
http:POST:/v1/session-map/projects/{id}/shadow/sync@internal/api/isolation_settings.go:401
http:GET:/v1/session-map/projects/{id}/timeline@internal/api/routes_conversation.go:126
http:GET:/v1/session-map/projects/{id}/vcs@internal/api/routes_conversation.go:134
http:POST:/v1/session-map/projects/{id}/vcs/init@internal/api/routes_conversation.go:135
http:GET:/v1/session-map/sessions/{sid}/project@internal/api/routes_conversation.go:139
http:GET:/v1/session-map/unassigned-sessions@internal/api/routes_conversation.go:137
http:GET:/v1/session-map/workspaces@internal/api/routes_conversation.go:65
http:POST:/v1/session-map/workspaces@internal/api/routes_conversation.go:66
http:DELETE:/v1/session-map/workspaces/{id}@internal/api/routes_conversation.go:69
http:GET:/v1/session-map/workspaces/{id}@internal/api/routes_conversation.go:67
http:PUT:/v1/session-map/workspaces/{id}@internal/api/routes_conversation.go:68
http:POST:/v1/session-map/workspaces/{id}/fork-node@internal/api/routes_conversation.go:70
http:GET:/v1/sessions/{id}/isolation@internal/api/isolation_settings.go:394
http:PUT:/v1/sessions/{id}/isolation@internal/api/isolation_settings.go:395
http:PUT:/v1/sessions/{session_id}/composition@internal/api/routes_proxy.go:373
http:GET:/v1/sessions/{session_id}/metrics@internal/api/gateway_router.go:460
http:GET:/v1/sessions/{session_id}/runtime@internal/api/gateway_router.go:458
http:PUT:/v1/sessions/{session_id}/runtime@internal/api/gateway_router.go:459
http:POST:/v1/sessions/{session_id}/subagents@internal/api/routes_system.go:102
http:GET:/v1/share/{id}@internal/api/routes_public.go:32
http:GET:/v1/shares@internal/api/routes_conversation.go:141
http:GET:/v1/skills/discover@internal/api/skill_handler.go:35
http:POST:/v1/skills/generate@internal/api/skill_handler.go:33
http:POST:/v1/skills/install@internal/api/skill_handler.go:32
http:POST:/v1/skills/{name}/register@internal/api/skill_handler.go:41
http:POST:/v1/skills/{name}/run@internal/api/skill_handler.go:38
http:POST:/v1/skills/{name}/upgrade@internal/api/skill_handler.go:45
http:GET:/v1/subagent/runs@internal/api/routes_system.go:88
http:GET:/v1/subagent/runs/{run_id}@internal/api/routes_system.go:89
http:POST:/v1/subagent/runs/{run_id}/cancel@internal/api/routes_system.go:93
http:GET:/v1/subagent/runs/{run_id}/events@internal/api/routes_system.go:90
http:POST:/v1/subagent/runs/{run_id}/rerun@internal/api/routes_system.go:97
http:POST:/v1/subagent/runs/{run_id}/steer@internal/api/routes_system.go:100
http:POST:/v1/subagent/sessions/{session_id}/cancel@internal/api/routes_system.go:94
http:POST:/v1/superagent/interrupt@internal/api/routes_superagent.go:544
http:POST:/v1/superagent/presence@internal/api/routes_superagent.go:535
http:GET:/v1/superagent/segment/{session_id}@internal/api/routes_superagent.go:538
http:GET:/v1/superagent/settings@internal/api/routes_superagent.go:529
http:PUT:/v1/superagent/settings@internal/api/routes_superagent.go:530
http:GET:/v1/superagent/status@internal/api/routes_superagent.go:532
http:GET:/v1/superagent/takeovers@internal/api/routes_superagent.go:525
http:POST:/v1/superagent/takeovers@internal/api/routes_superagent.go:526
http:DELETE:/v1/superagent/takeovers/{id}@internal/api/routes_superagent.go:528
http:PUT:/v1/superagent/takeovers/{id}@internal/api/routes_superagent.go:527
http:GET:/v1/system/browser-status@internal/api/routes_system.go:39
http:GET:/v1/system/components@internal/api/degraded_handler.go:179
http:GET:/v1/system/components@internal/api/routes_system.go:37
http:GET:/v1/system/pulse@internal/api/isolation_settings.go:390
http:GET:/v1/system/spans@internal/api/routes_system.go:42
http:GET:/v1/system/traces@internal/api/routes_system.go:43
http:GET:/v1/system/workspace-isolation@internal/api/isolation_settings.go:385
http:PUT:/v1/system/workspace-isolation@internal/api/isolation_settings.go:386
http:POST:/v1/system/workspace-isolation/shadow-config@internal/api/isolation_settings.go:410
http:GET:/v1/system/workspace-isolation/shadows@internal/api/isolation_settings.go:413
http:POST:/v1/system/workspace-isolation/shadows/sweep@internal/api/isolation_settings.go:414
http:GET:/v1/tools@internal/api/routes_system.go:27
http:GET:/v1/traces@internal/api/routes_system.go:52
http:GET:/v1/traces/{trace_id}@internal/api/routes_system.go:53
http:GET:/v1/traces/{trace_id}/graph@internal/api/routes_system.go:55
http:POST:/v1/uploads@internal/api/uploads.go:690
http:GET:/v1/uploads/{id}@internal/api/uploads.go:693
http:PUT:/v1/uploads/{id}/chunks/{index}@internal/api/uploads.go:692
http:POST:/v1/uploads/{id}/complete@internal/api/uploads.go:694
http:GET:/v1/usage/budget@internal/api/routes_system.go:41
http:GET:/v1/zcode-plugins@internal/api/zcode_plugins_handler.go:25
```

</details>

### 6.2 Desktop IPC pending（61 条）


<details>
<summary>61 条 IPC pending 的完整 id 与工作包（点击展开）</summary>

```text
ipc:desktop:begin-two-factor  [P0-5B]
ipc:desktop:browser-view-attach  [P0-5A]
ipc:desktop:browser-view-back  [P0-5A]
ipc:desktop:browser-view-close-tab  [P0-5A]
ipc:desktop:browser-view-create-tab  [P0-5A]
ipc:desktop:browser-view-detach  [P0-5A]
ipc:desktop:browser-view-forward  [P0-5A]
ipc:desktop:browser-view-get-state  [P0-5A]
ipc:desktop:browser-view-list-tabs  [P0-5A]
ipc:desktop:browser-view-navigate  [P0-5A]
ipc:desktop:browser-view-network-policy  [P0-5A]
ipc:desktop:browser-view-reload  [P0-5A]
ipc:desktop:browser-view-set-bounds  [P0-5A]
ipc:desktop:browser-view-set-visible  [P0-5A]
ipc:desktop:browser-view-state  [P0-5A]
ipc:desktop:browser-view-status  [P0-5A]
ipc:desktop:browser-view-switch-tab  [P0-5A]
ipc:desktop:check-update  [P0-5A]
ipc:desktop:confirm-two-factor  [P0-5B]
ipc:desktop:copy-text  [P0-5A]
ipc:desktop:disable-two-factor  [P0-5B]
ipc:desktop:get-app-info  [P0-5A]
ipc:desktop:get-device-bridge-status  [P0-3]
ipc:desktop:get-device-id  [P0-3]
ipc:desktop:get-device-settings  [P0-3]
ipc:desktop:get-engine-env-settings  [P0-5A]
ipc:desktop:get-global-shortcuts  [P0-5A]
ipc:desktop:get-hello-availability  [P0-5B]
ipc:desktop:get-model-config  [P0-5A]
ipc:desktop:get-os-account  [P0-5B]
ipc:desktop:get-two-factor-status  [P0-5B]
ipc:desktop:grant-project-root  [P0-5A]
ipc:desktop:install-mount-dep  [P0-5A]
ipc:desktop:install-update  [P0-5A]
ipc:desktop:mount-deps-status  [P0-5A]
ipc:desktop:notify-native  [P0-5A]
ipc:desktop:open-path  [P0-5A]
ipc:desktop:open-setup  [P0-5A]
ipc:desktop:pick-directory  [P0-5A]
ipc:desktop:pick-document  [P0-5A]
ipc:desktop:project-roots  [P0-5A]
ipc:desktop:regenerate-recovery-codes  [P0-5B]
ipc:desktop:relaunch-app  [P0-5A]
ipc:desktop:restart  [P0-5A]
ipc:desktop:restart-component  [P0-5A]
ipc:desktop:restart-local-backend  [P0-5A]
ipc:desktop:revoke-project-root  [P0-5A]
ipc:desktop:runtime-stage  [P0-5A]
ipc:desktop:save-engine-env-settings  [P0-5A]
ipc:desktop:save-model-config  [P0-5A]
ipc:desktop:set-api-url  [P0-5A]
ipc:desktop:set-global-shortcut  [P0-5A]
ipc:desktop:shell-graphics  [P0-5A]
ipc:desktop:shell-process-memory  [P0-5A]
ipc:desktop:test-api-url  [P0-5A]
ipc:desktop:tray-unread  [P0-5A]
ipc:desktop:update-status  [P0-5A]
ipc:desktop:verify-lock-password  [P0-5A]
ipc:desktop:voice-listen  [P2]
ipc:desktop:voice-status  [P2]
ipc:desktop:wipe-local-data  [P0-5A]
```

</details>

### 6.3 静态工具 pending（68 条，按旧组列出）


- `memory`（4）：`recall`, `remember`, `forget`, `memory_search`
- `skills`（5）：`skill_list`, `skill_run`, `skill_install`, `skill_generate`, `skill_discover`
- `web`（2）：`web_search`, `web_fetch`
- `fs_read`（4）：`outline_file`, `glob_files`, `read_image`, `read_archive`
- `fs_write`（2）：`replace_in_files`, `delete_file`
- `shell`（3）：`shell_exec`, `execute_python`, `persistent_shell`
- `jobs`（4）：`run_in_background`, `job_output`, `job_kill`, `job_list`
- `code_exec`（1）：`run_code`
- `git`（5）：`git_status`, `git_diff`, `git_log`, `git_commit`, `git_branch`
- `delegation`（5）：`subagent`, `list_subagent_runs`, `read_subagent_result`, `rerun_subagent`, `resume_subagent`
- `browser`（11）：`browser_navigate`, `browser_click`, `browser_type`, `browser_read`, `browser_screenshot`, `browser_scroll`, `browser_get_state`, `browser_tab_list`, `browser_tab_create`, `browser_tab_switch`, `browser_tab_close`
- `media`（7）：`media_create`, `image_generate`, `vision_analyze`, `video_analyze`, `speech_to_text`, `text_to_speech`, `file_analyzer`
- `kb`（2）：`kb_list`, `kb_search`
- `pm`（4）：`prd_generate`, `tech_design`, `task_decompose`, `requirement_validate`
- `lsp`（2）：`lsp_definition`, `lsp_diagnostics`
- `planning`（2）：`compact_conversation`, `todo_write`
- `capability`（2）：`use_capability`, `tool_search`
- `utilities`（3）：`best_of_n`, `ask_user`, `read_tool_result`


### 6.4 页面 pending（20 条）


| 旧条目 id | 工作包 | 类型 |
| --- | --- | --- |
| view:ChangePasswordView | P1 | top-level view |
| view:InviteAcceptView | P1 | top-level view |
| view:KnowledgeDetailView | P1 | top-level view |
| view:KnowledgeSettingsView | P1 | top-level view |
| view:NotFoundView | P1 | top-level view |
| view:PricesView | P1 | top-level view |
| view:SchemaMismatchView | P1 | top-level view |
| view:ShareView | P1 | top-level view |
| view:StartupCenterView | P1 | top-level view |
| view:UserApiKeysView | P0-5B | top-level view |
| view:WelcomeView | P1 | top-level view |
| admin:AdminMonitor | P1 | Admin named route |
| admin:AdminPersonas | P1 | Admin named route |
| admin:AdminShares | P1 | Admin named route |
| admin:AdminDataStores | P1 | Admin named route |
| admin:AdminDiagnostics | P1 | Admin named route |
| admin:AdminService | P1 | Admin named route |
| admin:AdminKnowledgeConfig | P1 | Admin named route |
| admin:AdminMarketSources | P1 | Admin named route |
| admin:AdminDeps | P1 | Admin named route |


- 顶层 view pending 共 11 个：Welcome、InviteAccept、ChangePassword、UserApiKeys、BillingPrices（PricesView）、KnowledgeSettings、KnowledgeDetail、Share、SchemaMismatch、StartupCenter、NotFound。
- Admin 命名路由 pending 共 9 个：AdminMonitor、AdminPersonas、AdminShares、AdminDataStores、AdminDiagnostics、AdminService、AdminKnowledgeConfig、AdminMarketSources、AdminDeps。
- 另有旧 Admin 的 Layout、Dashboard、DatabaseManagement、RedisManagement 等非命名路由文件不属于 13 个命名路由口径，未纳入 38 条页面条目；这不代表它们已经实现。

## 7. 退役（retired）

**retired = 0。**

- 本交付没有找到一份可引用的产品决定，明确“某条旧路由/IPC/工具/页面永久退役且不再提供”。因此没有把任何条目标为 retired。
- 旧代码仍在 gpui-kit 树内；在本台账中，未实现的能力是 pending，不是 retired。等你（或产品 owner）做出书面决定时，再按下面格式填写：
  `retirement: { "product_decision": "...", "decided_by": "...", "decided_at": "YYYY-MM-DD", "evidence": "..." }`，并把 `status`/`disposition` 改为 `retired`。
- `python scripts/check_parity.py` 对 retired 缺少任一字段返回退出码 6；Rust parity 测试同样断言四项非空。

## 8. 校验、测试与 CI

### 8.1 命令

```powershell
python scripts/check_parity.py
# 退出码 0 只表示台账结构/证据合法；未关闭项仍然存在

cargo test -p chiron-contract
# 23 个既有 chiron-contract 单元测试 + 8 个新增 parity 集成测试
```

### 8.2 checker 的检查项

- 四份台账可加载、`schema == 1`、`items` 与 `counts` 严格一致（`items`、`by_status`、`by_work_package`、各源特有计数）。
- 台账 id 集合与源契约/冻结快照 **逐条相等**：无缺失、无孤儿、无重复。
- 只允许 `done/partial/retired/pending`；`disposition` 必须与状态对应；`work_package` 只允许 `P0-1..P0-5B/P1/P2`。
- `legacy` 旧来源证据必须与冻结源一致（HTTP 的 method/path/file/line/handler/source_path、IPC 的 channel/call/method、工具 group/tool/group_title、页面的 view/routes 或 admin path/component/router_line）。
- `done/partial`：`implementation` 与 `tests` 非空；路径为相对仓库的安全路径；文件存在且非空；实现不是 `tests/` 或文档；测试要么位于 `tests/`，要么文件内含 test 标记。
- `retired`：四个产品决定字段全部非空；非 retired 的 `retirement` 必须为 null。
- 输出每个资产的 done/partial/retired/pending/未关闭数，以及每个工作包的未关闭数；`--fail-on-open` 在未关闭数 > 0 时返回 7。

退出码（多个类别同时出现时按 2 → 3 → 4 → 5 → 6 的优先级取第一个）：

| 退出码 | 含义 |
| ---: | --- |
| 0 | 结构/证据合法（未关闭项允许存在） |
| 2 | 输入/加载/JSON schema 错误 |
| 3 | 源与台账 id 集合或计数不一致（缺失、孤儿、重复、计数漂移） |
| 4 | 非法状态/disposition/工作包，或 item 字段不一致 |
| 5 | done/partial 的证据路径错误（空、缺失、非代码、测试无标记等） |
| 6 | retired 缺少产品决定字段 |
| 7 | 使用 `--fail-on-open` 且仍有 partial/pending |
| 64 | 命令行参数错误（argparse） |

负向自检（使用临时副本，不改正式台账）：删一条 id → 3；非法 status → 4；非法 work_package → 4；done 的 tests 置空 → 5；done 的实现路径指向不存在文件 → 5；伪造 retired 且无 retirement → 6。

### 8.3 Rust parity 测试（8 个）

`rust/crates/chiron-contract/tests/parity.rs` 直接读取 JSON（不依赖 Python），验证：

1. 四份台账可解析，522/65/74/38 与 515/447/75、18 组/25 view/13 admin 计数精确；
2. HTTP id 集合 = `chiron_contract::ContractBundle` 内嵌 `http-routes.json` 推导的 id；
3. IPC id 集合 = `ContractBundle` 的 65 个 channel；
4. 工具 id 集合 = 冻结 `sources/tools.json` 的 18 组/74 个工具；
5. 页面 id 集合 = 冻结 `sources/pages.json` 的 25 views + 13 admin routes；
6. 状态/ disposition/工作包合法，notes 与 legacy 证据存在；
7. done/partial 的实现与测试路径真实存在、非空，测试有 test 标记；
8. retired 必须带完整产品决定字段，非 retired 的 retirement 必须为 null。

### 8.4 CI

`.github/workflows/rust.yml` 追加：

```yaml
      - name: Parity ledger
        working-directory: .
        run: python scripts/check_parity.py
```

`rust.yml` 的 push/pull_request paths 同时加入 `scripts/check_parity.py`；`contracts/**` 原本已在触发路径内。CI 的既有 `cargo test --workspace` 也会运行新的 parity 集成测试。

## 9. 如何更新台账

1. **不要新增/删除 id、不要改冻结基线**：台账是 main `614145f8a2` 的冻结映射。正常演进只改 item 的状态/实现/测试/备注/工作包字段；`id`、`legacy`、`frozen.commit` 保持不变。若 main 基线前进，另开 P0-0 revision：新 commit + 重新冻结源 + 在变更报告中说明 id 增删，而不是原地改 id。
2. 用 `id` 找到目标 item（HTTP 的 id 含 method/path 和 main 源文件行号；工具 `tool:<group>/<tool>`；页面 `view:<View>` / `admin:<Name>`；IPC `ipc:desktop:<channel>`）。
3. 只改以下字段：
   - `status`：`pending` → `partial`/`done` →（仅产品决定后）`retired`；`disposition` 必须同步为 `pending`/`alternative`/`equivalent`/`retired`。
   - `work_package`：`P0-1..P0-5B/P1/P2` 之一，按 §3 的工作包口径。
   - `rust_counterpart`：Rust 路径/能力；pending 留空字符串。
   - `implementation`：真实的业务实现文件（相对仓库根，不能是 `tests/`/docs）。
   - `tests`：真实验收测试文件；若为内联测试，填写含 `#[test]`/`#[tokio::test]`/`#[gpui_kit::test]` 的源文件，或放在 `*/tests/*`。
   - `notes`：必填、非空；写明对应关系与差距。`partial` 不要写成“已完成”。
   - `retirement`：仅 `retired` 使用，四项字段全部非空。
4. 更新 `counts`：`items` 不变；变更状态/工作包后，用脚本报错中的 expected 值更新 `by_status` / `by_work_package`（HTTP 另有 `unique_method_path`/`unique_url_endpoints`/`duplicate_url_endpoint_pairs`，只有冻结源变化时才变）。不要为了“变绿”而改计数或删除 item。
5. 跑校验：
   ```powershell
   python scripts/check_parity.py
   cargo test -p chiron-contract
   ```
   再跑相关模块的真实产品测试（例如 `cargo test -p chiron-gateway` / `cargo test -p chiron-ui`），并在 PR/报告里附上“旧条目 → 实现 → 验收测试”的证据。
6. **done 的门槛不是脚本通过，而是语义等价**：脚本只能证明路径存在、测试有标记、id 对齐。审核人必须确认旧字段/边界/错误码/权限与产品调用链真的覆盖；仅库、仅 README、仅单测、仅页面模块但未接入 AppShell 的，保持 partial 或 pending。
7. 退役前先把产品决定写入 `retirement.product_decision`/`decided_by`/`decided_at`/`evidence`；没有决定就继续 pending。

字段形状示例（以 done 的 `GET /v1/admin/users` 为例；其他资产同理，`legacy` 不手改）：

```json
{
  "id": "http:GET:/v1/admin/users@internal/api/admin.go:56",
  "legacy": { "contract": "contracts/http-routes.json", "method": "GET", "path": "/v1/admin/users", "...": "..." },
  "status": "done",
  "disposition": "equivalent",
  "work_package": "P1",
  "rust_counterpart": "GET /v1/admin/users",
  "implementation": ["rust/crates/chiron-gateway/src/admin.rs"],
  "tests": ["rust/crates/chiron-gateway/tests/admin.rs"],
  "retirement": null,
  "notes": "旧路由由 Rust 等价承接；实现与验收测试见字段。"
}
```

## 10. 交付文件与边界

新增：

- `contracts/parity/http-routes.json`：522 条 HTTP 台账；
- `contracts/parity/desktop-ipc.json`：65 条 IPC 台账；
- `contracts/parity/tools.json`：18 组 / 74 个静态工具台账；
- `contracts/parity/pages.json`：25 view + 13 Admin 命名路由台账（共 38）；
- `contracts/parity/sources/tools.json`、`contracts/parity/sources/pages.json`：main 冻结源快照；
- `scripts/check_parity.py`：台账校验脚本（只读，默认不修改文件；`--fail-on-open` 可选门禁）；
- `rust/crates/chiron-contract/tests/parity.rs`：8 个 Rust parity 集成测试；
- `reports/main-parity-ledger-2026-12-31.md`：本报告。

修改：

- `.github/workflows/rust.yml`：触发路径加入 `scripts/check_parity.py`，并在 Test 之后追加 `Parity ledger` 步骤（`working-directory: .`）。

未改：

- 业务代码、其他 contracts/docs、版本号；`chiron-contract/Cargo.toml` 未改（`serde_json` 已是依赖）；未 `git commit`。并行 agent 的工作树改动未被覆盖或回滚。

已知边界：

- 本台账的 Rust 状态是 HEAD `6ea7b6e` 的快照；工作树在途改动合并后需要 owner 更新 §4/§5，再跑 §9 的两条命令。
- `partial`/`done` 的语义判定来自深度报告与代码/测试人工核对；脚本负责结构和证据存在性，不替代产品行为验收。
- 没有 retired 项，也没有伪造退役决定。
