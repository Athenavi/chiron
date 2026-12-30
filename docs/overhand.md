# Chiron Rust/GPUI 重写交接

日期：2026-12-30 · 分支：`gpui-kit`

> 状态与验收以 [`prd-gpui-kit-rewrite.md`](prd-gpui-kit-rewrite.md) §1.1 为准。本文件只保留
> 接手所需的环境、验证入口与未完成事项，不再重复各里程碑的历史明细。

> 2026-12-30 第三波更新：DSH 全量视觉重构已落盘全部 16 个 PageHost 槽位与各页真实第一切片；
> 逐页能力、schema v6–v12、当前验证和未完成项见 [`dsh-visual-redesign.md`](dsh-visual-redesign.md)
> §4.1、§6。下文 §4 中“页面未实现/仅 Chat 可用/Workbench 空占位”等描述是第二波前的历史快照，
> 已被本波取代；真实 Chrome/Edge 与桌面窗口视觉验收仍待做。

## 1. 当前基线

- 最新 `main` 已提取并合入（`c98b7af`），最新旧栈更新在分支上都可见；旧项目文档按既定清理决策保持删除。
- Rust workspace 共 10 个 crate：`chiron-contract`、`chiron-client`、`chiron-cli`、`chiron-desktop`、
  `chiron-engine`、`chiron-gateway`、`chiron-platform`、`chiron-store`、`chiron-ui`、`chiron-web`。
- `gpui-kit` 固定 `=1.2.0`；UI 与 wasm 只启用 `gpui-pre`/`component`/`assets`，不启用 `web-threads`。
  `gpui_platform_web 0.3.0` 通过根 `rust/Cargo.toml` 的 `[patch.crates-io]` 使用本地
  `rust/vendor/gpui_platform_web/`（输入镜像修复；升级 gpui-kit/gpui 时须评估上游并重跑回归）。
- 用户 2026-12-30 追加 **DSH 全量视觉重构**：保留 Chiron 品牌、桌面+Web 同时、全部页面真实实现并
  完整接线；执行跟踪见 [`dsh-visual-redesign.md`](dsh-visual-redesign.md)。第三波已让 PageHost
  （16 槽：15 个导航页 + Login）全部接入真实第一切片，Chat 内建；逐页能力/缺口见跟踪文档 §4.1。
  真实 Chrome/Edge 与桌面窗口视觉/IME 验收仍待完成。
- 已完成十八批 M1/M2 垂直切片：可交互 `AppShell`（可注入 client、加载/发送消息、流式回复与 thinking 过程、工具/审批卡含 edit、停止按钮与 Token 用量展示的 Chat）、桌面组合根
  （单实例 + SQLite + 回环网关）、
  SQLite v5 作用域持久化与按用户偏好、网关 Argon2id/摘要令牌/RBAC/SSE 鉴权、按用户+租户的会话隔离、
  EventBus 作用域过滤、消息/回合/事件作用域仓储与消息 HTTP API、桌面真实客户端注入、
  `chiron-client`（native/wasm 真实 HTTP/SSE、消息/回合、会话级事件订阅、审批/取消 API）、
  Web 同源客户端注入、工具注册/审批/取消路由与 Chat 工具卡/审批/停止、工具历史 metadata 回放、
  同会话并发保护/启动 running 恢复、桌面受限工作区工具、最新 release + 真实网关浏览器 smoke、
  网关 Agent 回合执行与桌面 OpenAI 环境注入、
  引擎 AgentRuntime 与 OpenAI-compatible 流式
  Provider、真实 provider 经网关的本地 stub 端到端测试、wasm 应用壳及 Chrome/Edge 的 dev/release
  真实 headless smoke、第 10 个 crate `chiron-cli`（serve/migrate/health + `--web-dir` 原生托管
  chiron-web dist）、`reasoning_content/reasoning`→thinking 流式事件与 Chat 思考过程卡、
  最新 release + 真实 CLI 网关 + 本地 OpenAI stub 的 Chrome/Edge 端到端 streaming 验证、
  旧栈 54 文件失效文档引用 B1 清理、工作区工具下沉引擎并由桌面/CLI `--workspace` 共用、
  Chat Token 用量展示、Chrome/Edge 四场景真实浏览器工具闭环（Approve/Reject/Edit/Stop）、
  edit 审批历史 tool_calls 参数一致性修复、旧栈 README 引用 B1 第二批清理、
  网关未知账号/无口令 dummy Argon2 时序均衡与口令登录失败限流、
  vendored gpui_platform_web 的选区受限输入镜像修复与 Chrome/Edge 一次 `Input.insertText` 回归、
  网关 bcrypt 0.19 旧摘要兼容与 Argon2id 升级、Chrome/Edge 只读工具及已落库会话的刷新/CLI 重启恢复
  （各 57/57 检查）、历史工具调用回放（网关白名单投影、客户端 DTO、Chat 只读历史卡；
  Chrome 116/116、Edge 64/64 真实浏览器验收通过，详见 §4.1）。
  **这些是垂直切片，不代表 M1/M2 已经出口。**
- Rust 与旧栈契约已从合并后的源码重新提取：HTTP 路由 522 条（`/v1` 512 条）、desktop IPC 65 个
  （未映射 28 个）、前端 API 路径 197 条（未命中 30 条）、SSE 7 族。

## 2. 关键入口

- 生命周期与配置：`rust/crates/chiron-desktop/src/{main.rs,runtime.rs,config.rs,agent.rs}`。
- 网关：`rust/crates/chiron-gateway/src/{router.rs,agent.rs,auth.rs,login_rate_limit.rs,sqlite.rs,session.rs,rbac.rs,events.rs}`。
- 存储：`rust/crates/chiron-store/src/{migrations.rs,schema.sql,schema_v2.sql,store.rs,model.rs}`。
- 客户端：`rust/crates/chiron-client/src/{lib.rs,client.rs,http.rs,native_sse.rs,config.rs,error.rs}`。
- 引擎：`rust/crates/chiron-engine/src/{provider.rs,tool.rs,workspace.rs,runtime.rs,openai.rs,client.rs,sse.rs}`。
- UI/Web：`rust/crates/chiron-ui/src/{shell.rs,theme.rs,tokens.rs,i18n.rs}`、
  `rust/crates/chiron-web/src/lib.rs`、`rust/crates/chiron-web/web/index.html`。
- Web 输入补丁：`rust/vendor/gpui_platform_web/{PATCHES.md,src/input_diff.rs,src/events.rs}`；原生单测
  与浏览器回归报告分别见 `PATCHES.md`、`reports/browser-e2e-input-fix.md`。
- 契约快照与提取：`contracts/*.json`、`scripts/extract_contracts.py`。
- 运维 CLI：`rust/crates/chiron-cli/src/{main.rs,args.rs,server.rs,migrate.rs,health.rs,provider.rs}`。

## 3. 验证命令

在 `rust/` 下：

```powershell
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo check -p chiron-web --target wasm32-unknown-unknown
cargo check -p chiron-client --target wasm32-unknown-unknown
$env:RUSTDOCFLAGS = "-D warnings"; cargo doc --workspace --no-deps
cargo test --manifest-path vendor/gpui_platform_web/Cargo.toml --target-dir target
```

仓库根：

```powershell
python scripts/extract_contracts.py --check
python scripts/check_ci_gates.py
go build -mod=mod ./...   # 旧的 vendor/ 是未跟踪的本地残留，不要提交
```

## 4. 未完成事项（按优先级）

0. **DSH 全量视觉重构（用户 2026-12-30 直接命令，当前最高优先）**：保留 Chiron 品牌、桌面+Web
   同时、全部页面真实实现并完整接线；跟踪与验收门槛见 `docs/dsh-visual-redesign.md`。第一波已提交
   `84a19a9`：完成
   DSH token/主题基础（`dsh_tokens.rs`/`dsh_theme.rs`：82 静态色、111 语义色、27 排版角色；旧
   `ChironTheme` 兼容映射；UI 测试 143→163）与桌面启动 Tokio runtime 修复（`ui_runtime.rs`；
   desktop 测试 22→26；真实启动 hydration 200、无 panic；CUA 截图授权超时，窗口视觉尚未验）。
   第二波完成：基础组件/69 个内嵌 Lucide 图标（新增 36 测试，UI 199）、按用户/租户偏好的 schema v5
   持久化与 `GET/PUT /v1/preferences`、`PATCH /v1/sessions/{id}` 重命名及 native/wasm client；CORS
   补齐 SSE 预检头；全工作区 790 passed。页面真实接线审计完成：16 页 0 页完整，仅 Chat 有真实主链、
   Home/Settings 部分真实，详见 [`reports/dsh-page-wiring-audit.md`](../reports/dsh-page-wiring-audit.md)。
   下一波：Shell/AppFrame/Chat 视觉迁移，同时接入登录 UI、偏好详情、会话重命名/删除/管理；随后按
   审计 G1–G7 分组补齐各领域真实后端/页面与最终 Web/桌面/E2E 验收，不得用占位或假成功冒充完成。
1. **网关/安全**：EventBus 已按 tenant/owner/session 过滤；消息、回合、事件仓储已有作用域 API
   （旧 API 仍保留并标 deprecated）；消息/assistant/tool 内部写入与引擎落库、metadata 历史回放已接；
   同会话并发返回 409、启动恢复 running 回合并标记 failed；旧会话迁移后无归属、HTTP 层不可见，
   需设计显式认领/迁移；客户端 wasm 已用
   fetch 流式 SSE（不依赖 EventSource）。已加入未知/无口令/损坏摘要的 dummy Argon2 时序均衡
   （锁外校验）与带口令登录失败限流（默认 10 次/15 分钟、最多 10k 个 key；
   identifier+canonical peer IP 固定窗口，429+`Retry-After`，成功清除/过期恢复，容量满淘汰最早窗口；
   配置为 `CHIRON_GATEWAY_LOGIN_RATE_LIMIT_*`，见 `login_rate_limit.rs`）。`bcrypt 0.19` 兼容
   `$2a$`/`$2b$`/`$2y$` 旧摘要，正确口令后重哈希为当前 Argon2id 并尽力写回（InMemory CAS；SQLite
   重读后更新，与并发改密有极小 TOCTOU；失败保留旧摘要、下次登录重试；日志不含口令/哈希），bcrypt
   耗时随摘要 cost 与 Argon2id 不同且只取前 72 字节。限流仅在进程内，多实例/重启不共享，无全局 IP
   限流或随机 identifier 的 CPU 防护；同一 NAT/反代出口共享 identifier 桶，取不到 peer 时退化为
   identifier-only。令牌轮换尚未实现。
2. **引擎到产品链路**：文本回合执行已接网关/客户端/Chat，会话 SSE 已实时推送 text/工具/审批事件；
   受限工作区三工具（list/read/write）已下沉 `chiron-engine::workspace`，桌面与 CLI `--workspace`
   共用；审批 approve/reject/edit 路由与 Chat 的
   approve/reject/edit/停止交互已具备；工具调用历史持久化/回放、同会话 409 串行化、启动 running
  恢复已实现；真实 OpenAiCompatibleProvider 经网关/审批/错误路径已用本地 SSE stub 端到端测试；
   edit 审批后历史 tool_calls.arguments 已同步为编辑后参数（事件保留原参数审计）；
   已有 thinking 增量与 Chat 过程展示（不落库）以及最终 Token 用量展示，仍缺更多生产工具（shell/Git/网络）、
   审批票据/active 占用的跨进程协调；
   Provider 配置目前只有桌面环境变量，凭据持久化/设置页未落地；真实外部 LLM 未测试；重试、断流恢复、
   压缩/预算/持久化尚未接线。
3. **桌面/UI**：桌面与 Web 入口均已注入真实 `HttpChironClient`（失败时降级）；Chat 已能加载/显示
   消息、发送后自动生成回合、按 SSE text 增量流式显示并由最终响应校准，展示临时工具卡、
   审批批准/拒绝/编辑并支持停止按钮；持久化 assistant 工具调用与 tool 结果在完成后/刷新后
   以只读历史工具卡回放（无空气泡/重复工具气泡，无审批按钮）；桌面具备受限工作区工具；已有
   可折叠 thinking 过程卡与
   最终 Token 用量；但无 Markdown/附件；长 assistant 消息换行/流式 thinking 已在最新 release 的
   Chrome/Edge 验证；桌面首次 hydration 的 Tokio runtime panic 已修复并经真实启动日志确认，
   真实桌面窗口视觉/IME 仍待验收；
   Chat 默认 HTTP 超时 30s，可能短于网关 300s 回合超时；
   桌面在窗口打开前
   最多等待本地服务就绪 10s（不等待外部网络），启动失败仅日志降级、无窗口内错误提示；
   真实窗口、托盘、快捷键、
   DPAPI/Windows Hello、自动更新、IME/高 DPI/RTL 未做人工验收。
4. **Web/客户端**：Chrome/Edge 的真实全链路 smoke 已通过（最新历史卡验收 release wasm 24.17MiB，真实
   `chiron-cli serve --web-dir` 同源托管 + 本地 OpenAI stub）：bootstrap/会话/messages/run_turn/
   SSE text+thinking/最终回复/长消息换行/Token 用量，以及 `--workspace` 下工具卡/Approve/Reject/
   Edit/Stop（Chrome/Edge 各四场景）均验证；随后只读工具（同一条 assistant 消息内 `list_files` +
   `read_file` 两个调用，无审批按钮/请求）与已落库会话恢复也通过：刷新、CLI 用同一 data-dir 重启并从
   新 origin 重开页面均恢复同一 5 条消息，重启后发送新消息完成第二回合（55/22）；各 57/57 检查，
   0 HTTP 错误/console.error/异常，DB 1 会话/7 消息/2 回合；报告
   `reports/browser-e2e-persistence-smoke.md`。随后重建 release wasm（25,343,769 B / 24.17MiB）真实验收
   历史工具调用回放：Chrome 的 READ/WRITE/EDIT 116/116、Edge 的 READ 64/64 通过；完成后与刷新后
   均显示历史只读工具卡（工具名/参数/结果，成功/失败状态，无审批按钮），content 为空的 assistant
   不再显示空气泡，已配对 tool 结果不重复为独立气泡，EDIT 历史参数为编辑后参数；报告
   `reports/browser-e2e-history-smoke.md`。网关只按角色投影 assistant `tool_calls` 与 tool
   `tool_call_id`/`is_error`，原始 metadata 不外泄。仍缺：Token 用量不持久化
   （按当前设计清空）、待审批中刷新/重启恢复
   （未验证，网关无列出 pending approval 的 GET 路由）、并行工具执行（同消息多个 tool_calls 当前
   顺序执行）、审批超时/重试、等待审批时取消、断流重连/失败恢复。gpui-platform_web 0.3.0 整段替换
   共享前缀时丢前缀的输入镜像缺陷已由本地 vendored patch 修复，Chrome 153/Edge 159 各以一次
   `Input.insertText` 替换通过 28/28 检查（报告 `reports/browser-e2e-input-fix.md`）；补丁只在
   `gpui_platform_web 0.3.0` 下生效，升级 gpui-kit/gpui 时须重跑该回归并评估删除 vendor；
   WebGL2 回退、Firefox/Safari、真实桌面浏览器交互/IME/RTL/高 DPR、长时性能未测；探索性运行曾见
   账号头短暂空白但正式 Chrome/Edge 重跑未复现，原因未定位。
5. **CLI**：`chiron-cli` 已有 serve/migrate/health + `--web-dir` 同源静态托管（回环默认、非回环
   显式开关、SQLite、可选 OpenAI 文本 provider、Ctrl-C 关闭；API 优先、SPA fallback、安全头/路径
   穿越防护）+ `--workspace` 复用引擎工具集（本地 stub 的 write_file 审批 E2E 已通过）；仍缺
   start/stop/status/import-legacy/守护进程化，
   非回环部署受本地引导闸门限制，web 根内符号链接视为可信部署内容。
6. **旧栈清理**：B1 第一批已完成 54 个文件的失效文档引用清理（该批路径零残留，仅注释/帮助文案，
   Go/Python/编码/门禁验证通过）；第二批已清理剩余项目级 README 说明（仅 1 个 Vue 注释需改，
   其余均为夹具/示例/真实子文档；.gitignore 的 README 指代同步移除）；其余冗余注释、无引用死代码与
   B2–B7 业务删除仍按 PRD §11 门禁推进。

## 4.1 历史工具回放边界与桌面启动状态（当前快照）

- 历史工具卡只读：不显示也不发送 Approve / Reject / Edit；待审批中刷新/重启恢复仍未实现
  （网关无列出 pending approval 的 GET 路由，hydration 只恢复已落库消息）。
- 工具参数与结果仍全量进入 `GET /v1/sessions/{id}/messages`、turn 响应和客户端 DTO；
  Chat 展示时的 400/600 字符只是显示摘要，不是 API 限制或脱敏。
- 历史配对按 assistant 工具调用批次进行：新的 assistant 或 user 消息会结束上一批未配对调用；
  重复 `tool_call_id` 在批次内按顺序消费、不跨回合；未配对调用显示“未完成”，旧数据或孤立
  tool 消息仍作为普通工具气泡原样显示。
- 旧消息或损坏 metadata 安全回退：assistant 不输出 `tool_calls`，tool 不伪造
  `tool_call_id`/`is_error`；角色不匹配的 metadata 同样忽略，原始 metadata 与未知键不进入响应。
- 已在 Chrome 153 / Edge 159 验证 READ/WRITE/EDIT 的历史卡（116/116、64/64）；未做真实桌面窗口、
  读屏/IME/高 DPI 人工验收。Token 用量不持久化；并行工具、审批超时/重试、等待审批时取消、
  断流重连/失败恢复仍未实现或未验证。
- 真实桌面启动：原先首次 hydration 在 GPUI 主线程调用 reqwest 触发
  `there is no reactor running, must be called from the context of a Tokio 1.x runtime` panic；
  已由桌面专用 `UiRuntime`（`rust/crates/chiron-desktop/src/ui_runtime.rs`）包住事件循环修复，
  desktop 单测 22→26，真实 debug 启动 hydration POST/GET 200、窗口标题 Chiron、无 panic、单实例与
  优雅退出正常。CUA 访问授权超时，**真实窗口截图与窗口内交互/视觉仍未验收**；Windows 以外的桌面
  事件循环也未验证。

## 4.2 DSH 第三波交接快照（2026-12-30）

- **页面**：PageHost 16 槽全部接入（Home/Settings/Workbench/Profile/Billing/Models/Notifications/
  Knowledge/Memory/Skills/Agents/Plugins/Market/Admin/Media/Login），Chat 内建；Login 已补本机
  local owner 免密登录（`bootstrap_local`）。每页接真实 client，
  但都是第一切片；逐页能力/缺口见 [`dsh-visual-redesign.md`](dsh-visual-redesign.md) §4.1。重点限制：
  Plugins 只读运行时清单；Market 仅本地索引 + 纯数据 Skill 安装；Media 的二进制上传 UI/缩略图未做；
  Admin 仅用户角色 + 审计；Agents 仅同步 one-shot run 且 UI 未提供运行入口；Models 仅单一配置
  Provider；Workbench 只读。
- **数据**：SQLite schema v12（v6 notifications、v7 memory、v8 knowledge、v9 skills、v10 agents、
  v11 audit、v12 media）；只追加迁移，旧数据保留；新领域均按鉴权与 tenant+user 作用域工作。
- **验证**：`cargo test --workspace` **1177 passed / 0 failed / 18 ignored**；
  `cargo test -p chiron-ui --lib` **379 passed**；`cargo fmt --all -- --check`、
  `cargo check -p chiron-web --target wasm32-unknown-unknown` 与
  `cargo clippy --workspace --all-targets -- -D warnings` 通过。真实 Chrome/Edge、桌面窗口
  截图/点击/IME 与新 UI 的 E2E 尚未做，历史浏览器报告只覆盖旧 UI。
- **下一步**：先做真实浏览器/桌面验收并修复可见问题；再按 §4.1 补各页 parity；PRD 彻底重写/冗余清理
  与旧栈 B2–B7 删除继续，不在本波宣称完成。

## 5. 环境注意

- Windows + PowerShell；不要用 `rg`（不可用）。Rust 工具链固定 `1.100.1`。
- 首次 compiles 依赖下载较慢；target 目录会增至数 GB。多个 agent 并行时 Cargo 会互相排队。
- `main` 带来的本地 `vendor/` 不被 git 跟踪；它可能过期，Go 验证请用 `-mod=mod`。
- 如需重做契约抽取，先运行 `python scripts/extract_contracts.py`，再同步
  `chiron-contract` 的计数常量与文档。
