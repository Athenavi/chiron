# Chiron Rust + GPUI Kit 1.2 重写规划 PRD

| 项 | 内容 |
| --- | --- |
| 文档版本 | v1.1（执行稿） |
| 日期 | 2026-12-30 |
| 分支 | `gpui-kit` |
| 状态 | 执行中（M1/M2 垂直切片推进 + 2026-12-30 DSH 第三波页面第一切片；旧栈按 §11 门禁分批保留） |
| 范围 | 全栈 Rust 重写 Chiron；以 `gpui-kit 1.2.0` 重做桌面/Web 前端；分批移除旧 Electron/Vue/Go/Python 栈 |
| 关联材料 | `reports/m0-spike-report.md`、`docs/overhand.md`、`contracts/*.json`、https://github.com/longbridge/gpui-kit |

---

## 1. 执行摘要

在 `gpui-kit` 分支把 Chiron 从「Electron + Vue + Go 网关 + Python 引擎 + PG/Redis/PageIndex 多进程」
重写为**单一高性能 Rust 技术栈**：桌面端是一个原生 GPU 渲染的 `gpui-kit 1.2.0` 应用，进程内运行
网关、Agent 引擎与本地存储；团队服务端是同一套 Rust 库组成的独立服务；Web 客户端是同一套 UI 代码
编译成的 wasm。

三条主线：

1. **性能 1000%（10×）**：以可复现的基准把启动、内存、包体、页面切换、大文件编辑、流式渲染、
   网关吞吐、Agent 循环本地开销等**本地可控指标**做到相对旧版 ≥10× 改善（或达到绝对上限指标），
   基线由 M1 实测并冻结口径（见 §4）。
2. **前端重新设计**：用 `gpui-kit 1.2.0` 的 Dock、虚拟化表格/列表、Tree-sitter 编辑器、Diff、
   Markdown/HTML、原生图表、AppMenuBar、Command Palette、完整键盘/无障碍与 30+ 主题，重做全部页面
   （见 §7）。
3. **分批清理旧栈**：按里程碑逐批移除 Electron、Vue、Go、Python（仅保留少量脚本与过渡期 PageIndex
   sidecar），同步移除冗余注释、过时文档与死代码，最终仓库只留 Rust 实现、契约、资产与精简脚本
   （见 §11）。

当前进度：M0 运行时 spike 与 5 个 crate 骨架已完成（`gpui-kit 1.0.0`，可编译/可测/wasm check 通过）；
工作区已升级到 `gpui-kit =1.2.0` 并扩展到 9 个 crate。2026-12-30 已将最新 `main` 合入 `gpui-kit`，
并完成十八批 M1/M2 垂直切片（详见 §1.1）。

### 1.1 执行快照（2026-12-30）

- **DSH 视觉重构第三波（2026-12-30）**：AppFrame/Chat 的 DSH 首版视觉、全部页面真实第一切片与
  PageHost 16 槽接线落盘；SQLite v6–v12；全 workspace 1173 passed / 0 failed（77 suites，18 ignored），
  UI 375 passed。逐页能力/缺口见 [`dsh-visual-redesign.md`](dsh-visual-redesign.md) §4.1；真实
  Chrome/Edge/桌面视觉验收未做，页面不宣称完整 parity。
- **main 提取**：`origin/main@614145f` 已合入 `gpui-kit`（合并提交 `c98b7af`），旧栈最新代码全部进入分支；
  此前完成并提交的 Rust 检查点（`bd9e3aa`）保留，旧项目文档仍按既定清理决策保持删除。
- **工作区**：`chiron-contract` / `chiron-desktop` / `chiron-engine` / `chiron-gateway` /
  `chiron-platform` / `chiron-store` / `chiron-ui` / `chiron-web` / `chiron-client` / `chiron-cli` 共 10 个 crate；
  `gpui-kit` 固定 `=1.2.0`。工作区许可证与根 `LICENSE` 统一为 MIT。
- **引擎**：新增流式 Provider 抽象与 MockProvider、工具注册表、审批门、最大步数/取消控制的
  `AgentRuntime`；回合输出复用 `run_event` 契约并保证唯一终态。另落地 OpenAI-compatible
  Chat Completions 真实流式 Provider（SSE 文本/工具调用分片拼装、usage、错误/超时映射、
  API key 脱敏与 fail-closed），用本地 TCP stub 覆盖集成测试；同时修复既有的 SSE 残行诊断计数。
  新增 `ProviderEvent::ThinkingDelta`：OpenAI-compatible 解析 `reasoning_content`（缺失/空时回退
  `reasoning`，严格类型校验），`AgentRuntime` 映射为 `thinking` 事件（data.content）且不写入最终
  assistant 消息；引擎测试 91→100。
  审批 edit 现在同时把本回合内部/持久化 assistant `tool_calls.arguments` 同步为编辑后的 JSON，
  避免后续模型上下文出现“原始调用参数 + 编辑后工具结果”的不一致；已发出的 tool_call/approval
  事件仍保留原始参数作审计；engine 与 gateway 历史回放测试已更新。
- **网关**：口令改为 Argon2id + OS 随机盐，令牌与资源 id 改用 OS CSPRNG，令牌表只存 SHA-256 摘要；
  `/v1/sessions` 与 `/v1/events` 全部接入 Bearer 鉴权与最小 RBAC（`rbac` 模块）；
  会话按 `AuthUser.user_id + tenant_id` 隔离，越权访问统一 404，新增 401/403/吊销/跨租户回归测试。
  口令登录加固：不存在的账号、无口令账号与损坏/不支持的哈希均执行固定参数的 dummy Argon2id
  后返回与错误口令完全相同的 401；InMemory 与 SQLite 均释放存储锁后再校验。按“规范化 identifier +
  canonical peer IP”（不信任 X-Forwarded-For，取不到 peer 时只用 identifier）做进程内有界固定窗口
  失败限流：默认 10 次/900 秒、最多 10000 个 key，超限统一 429 + `Retry-After`，不调用校验也不签发
  令牌；成功登录清除，过期自动恢复，容量满淘汰最早窗口。阈值/窗口/容量可由
  `CHIRON_GATEWAY_LOGIN_RATE_LIMIT_{MAX_ATTEMPTS,WINDOW_SECS,MAX_KEYS}` 覆盖并校验必须为正数；
  空凭据本地 owner 引导、半凭据 400、GET/DELETE auth、会话/SSE/回合/审批/取消路径不受影响。
  gateway 测试 151→166，新增时序、统一响应、限流阈值/隔离/恢复/淘汰与回归覆盖。
  旧 bcrypt 兼容：新增 `bcrypt 0.19`（依赖解析 0.19.3），仅兼容导入口令的 `$2a$`/`$2b$`/`$2y$` 摘要；
  `$2x$`/`$2$`、未知算法与损坏摘要仍走 dummy Argon2id 后失败。bcrypt 校验及成功后的重哈希均在存储锁外；
  正确口令才会触发升级，以当前 Argon2id 参数重哈希，InMemory 用比较并交换、SQLite 重读确认后只更新该
  用户（`update_user` 无原子 CAS，与并发改密之间仍有极小窗口）；升级失败/并发冲突时本次登录成功、
  保留旧摘要并在下次登录重试，日志仅含 user_id 与固定文案。错误口令不升级，401/限流/令牌/其他路由
  语义不变；gateway 测试 166→172。
  EventBus 改为显式 `EventScope`（tenant 必填，可选 user/session），移除无作用域的
  `publish(String)`/`subscribe()`；SSE 订阅按已认证用户过滤，支持可选 `?session_id=` 收窄，
  同租户不同用户/不同租户/会话不匹配与 lag 后均不泄漏。
  新增作用域消息 HTTP API：`GET|POST /v1/sessions/{id}/messages`（chat:read/write），
  支持读取按 seq 排序的消息与追加 user 消息（内容 ≤48KiB，拒绝未知字段，原文保存/返回），
  InMemory 与 SQLite 适配器共用同一鉴权语义，越权会话 404、存储故障 500 fail-closed。
  对外消息（GET messages 与 turn 响应）按角色投影白名单工具字段：assistant 可带
  `tool_calls`（`id`/`name`/`arguments` 原始 JSON 文本），tool 可带 `tool_call_id`/`is_error`；
  与 Agent 历史回放共用严格解析，任一调用缺 id/name 时整份回退、坏/缺/角色不匹配的 metadata
  安全忽略，未知键与原始 metadata 永不序列化；旧消息不伪造工具字段，鉴权与错误语义不变。
  会话管理新增 `PATCH /v1/sessions/{id}`（chat:write；仅接受 title，trim/200 字符上限，越权 404）；
  用户偏好新增 `GET/PUT /v1/preferences`（分别需 chat:read/chat:write，按认证用户+租户隔离；默认
  `chiron-dark` + `zh-CN`，未知字段/非法值/缺失字段 400，401/403/500 语义完整），CORS 预检允许
  Authorization、Content-Type、Cache-Control、Last-Event-ID。
  新增文本回合执行 `POST /v1/sessions/{id}/turns`（空 JSON `{}`，chat:write）：用
  `AgentRuntime` + 注入的 Provider 对已落库消息运行回合，落库 turn、assistant/tool 消息与
  run_events，并以 `EventScope::for_session` 发布脱敏后的事件。AgentService 可通过
  `with_tools` 注入工具注册表（默认空表，网关不内置危险工具）；每个回合按
  tenant+user+session+tool_call 隔离审批票据（进程内一次性），新增
  `POST /v1/sessions/{id}/approvals/{tool_call_id}`（approve/reject/edit，edit 必须带合法 arguments）
  与 `POST /v1/sessions/{id}/cancel`（取消该用户/会话最新 active 回合）路由；审批票据 decisions
  会唤醒引擎，工具成功/拒绝/取消后落 tool 消息与事件。Provider 未注入返回 503；Provider 失败返回 200 + `status=failed`；
  回合超时默认 300s，可配；仅 SQLite 状态可注入 Agent。运行期间事件改为实时 drain：
  每条事件先持久化成功再立即发布（seq 顺序），持久化失败则取消 runtime 并 fail-closed；
  HTTP 响应仍为阻塞 JSON，但会话 SSE 可在请求仍挂起时收到 text 增量；新增可控 Provider/闸门测试。
  同一 `(tenant,user,session)` 现只允许一个 active/收尾中的回合，并发请求返回 409 `turn_conflict`；
  assistant.tool_calls 与 tool.tool_call_id/is_error 写入 messages.metadata 并在历史回放时恢复（旧数据/
  非法 metadata 有损回退）；`SqliteStore::recover_running_turns` 在 `AppState::with_sqlite_store`
  构造时把遗留 running 回合标 failed（幂等，带 finished_at/error）。
  新增真实 `OpenAiCompatibleProvider` 经网关路由的端到端测试（本地 OpenAI SSE stub，不触外网）：
  验证跨 chunk 工具调用拼装、approval 事件→审批路由→工具执行→第二轮完整消息序列化、
  approve/reject/错误脱敏与 messages/turn/run_events 落库一致性；覆盖真实 reqwest/SSE 链路。
- **存储与持久化闭环**：SQLite schema 升到 v5，除会话/消息/回合/运行事件外持久化用户、令牌摘要、
  JSON 设置、网关用户字段及按 `(tenant_id,user_id)` 隔离的 `user_preferences`（与全局 settings 分离；
  值 JSON 限 1024B，theme/language CHECK；v1–v4 可事务化升级），会话新增 owner/tenant 归属与数据库写入
  触发器；旧会话保持保留但对 HTTP 层 fail-closed 不可见。网关新增 SQLite 版
  AuthStore/SessionStore，认证路由与存储故障 fail-closed；桌面内嵌服务已共用同一个 SQLite store，
  并以跨重启测试验证 owner、令牌、会话与口令登录继续有效。
  消息/回合/运行事件仓储新增 `*_for(&SessionScope, ...)` 作用域 API，旧 API 保留并标记弃用；
  跨用户/租户/会话的读写一律 NotFound/InvalidInput，跨会话事件引用在事务内拒绝。
- **客户端层**：新增 `chiron-client`（trait + native HTTP 实现），覆盖本地引导、口令登录、当前会话、
  登出、会话 CRUD 与原生 SSE（Bearer、重连、Last-Event-ID、401 清 token）；公共类型复用
  `chiron-contract`。另加一条 client ↔ 真实 gateway 的跨 crate 集成测试，覆盖引导、会话 CRUD、
  已鉴权 SSE 事件与登出。
  wasm32 传输已替换为真实浏览器 `HttpChironClient`：fetch + AbortController + ReadableStream 的
  HTTP/SSE、共享协议解析层、Bearer/Last-Event-ID/401 清 token 与错误脱敏；native/wasm API 同名。
  wasm 端尚未做真实浏览器运行时 smoke（仅编译、clippy 与临时 cdylib 导出检查）。
  另新增消息客户端 API：`list_messages`/`send_message` 与 `MessageSummary`/`MessageListResponse`，
  native 与 wasm 同签名，真实 gateway 集成测试覆盖发送→列表顺序/原文/seq；timestamps 统一毫秒。
  再新增 `run_turn`/`TurnResult`（trait 与 native/wasm 同签名）；真实 gateway 集成覆盖
  bootstrap→create→send_message→run_turn(MockProvider completed/usage)→list_messages 的完整闭环。
  另增 `subscribe_events_for_session(session_id)`：GET `/v1/events?session_id=` 作为 query 值编码，
  native/wasm 保留 Bearer、SSE 解析、重连与 Last-Event-ID；真实 gateway 集成验证收到 text 增量。
  另增 `cancel_turn`（POST `/v1/sessions/{id}/cancel`）与
  `respond_approval`（POST `/v1/sessions/{id}/approvals/{tool_call_id}`，本地校验
  approve/reject/edit）；native/wasm 通过共享协议构造 URL/body，401/错误/脱敏沿用现有链路。
- **CLI**：新增第 10 个 crate `chiron-cli`：`serve --data-dir <DIR> [--bind ADDR] [--web-dir <DIR>] [--workspace <DIR>]`
  （默认回环、非回环需显式 `--allow-non-loopback`，SQLite + 全部网关路由、OpenAI 环境变量可选、
  Ctrl-C 优雅关闭）；`--web-dir` 时由同一回环源托管 chiron-web dist（API 优先、SPA fallback、
  正确 MIME、安全响应头/no-cache、路径穿越防护，非法目录在绑定/建库前拒绝）。`migrate --data-dir`
  （幂等打印 schema version）、`health [--url]`
  （校验 `/healthz` JSON，失败 exit 1）；严格手写参数解析，无配置/密钥落盘，serve 启动恢复
  running 回合；`migrate` 只迁移不恢复。`--workspace` 复用引擎共享工具注册表（见下）并在绑定/建库
  前校验；Provider 启用+workspace 时支持工具调用/审批；测试 35→41（含本地 OpenAI stub 经真实
  CLI bind/路由完成 write_file 审批→写入→第二轮回放→最终回复的 E2E）。
- **界面与桌面**：`AppShell` 支持 16 项导航、主题/语言切换、RTL、命令面板与页面骨架；
  桌面入口已替换 hello 占位，串起配置目录、单实例锁、SQLite store、仅回环的内嵌网关和优雅关闭。
  `AppShell::with_client` 可注入 `Arc<dyn ChironClient>`：Chat 页异步 hydration 用户与会话列表，
 支持加载/空态/错误重试/新建会话/点击选择，Home 显示最近会话；无 client 的旧构造行为保持不变。
  Chat 现可异步加载/显示真实消息转录，用 gpui-component `Textarea` 真实输入并发送 user 消息，
  支持加载/空/错误重试、发送中防重入、失败保留草稿、按会话/epoch 丢弃过期响应、成功去重追加并清空输入。
  发送成功后自动调用 `run_turn`，显示“正在生成回复”，成功时把 assistant/tool 消息按 id 去重、
  seq 排序合并；failed/cancelled/503/错误显示本地化“重试回复”（不重发 user 消息），切换会话或
  过期 epoch 的回复结果丢弃。回合期间同时建立会话级 SSE 订阅（握手成功才启动 run_turn），把
  `type=="text"` 的 `data.content` 增量按 seq/id 去重排序渲染为 streaming assistant 气泡；订阅
  失败则退回阻塞完成路径；最终 run_turn 响应为准，成功合并持久化消息后清除草稿，失败/取消清掉
  半截草稿并保留用户消息与重试入口。流式回合同时把 `tool_call`/`approval`/`tool_result` 归约为
  临时工具卡（按 id/seq 去重），等待审批时提供真实 Approve/Reject 按钮调用 `respond_approval`，
  生成/等待期间提供 Stop 按钮调用 `cancel_turn`；最终响应后清临时卡并保留持久化消息。UI 测试 95→119
  （含 75→94 个三语 i18n key）。
  Chat 长消息通过 `whitespace_normal` + min_w_0/w_full/相对行高修复单行裁切，滚动容器保持纵向滚动；
  等待审批卡新增 Edit：真实 Textarea 预填 arguments JSON，本地校验 JSON object 后调用
  `respond_approval("edit", Some(object), None)`，失败保留草稿可重试。UI 测试 119→124，三语 key 94→100。
  Chat 现独立归约并展示 `type=="thinking"` 的 `data.content`：与 text 同样按 seq/id 去重排序，
  流式期间在 assistant 气泡上方显示可折叠“思考过程”卡（默认展开、真实点击开关、长文本换行），
  不写入消息；最终/失败/取消/切换会话时清空。UI 测试 124→129，三语 key 100→103。
  Chat 还从最终 `TurnResult` 保存/展示当前会话 Token 用量（input/output，completed/failed/cancelled
  均以最终响应为准，SSE usage 不提前显示；新回合/重试/切换/新建/hydration/重载清空），增加
  `chat.usage*` 三语 key（103→106）；UI 测试 129→136。
  Chat 还回放持久化历史工具调用：客户端 `MessageSummary` 新增 `tool_calls`/`tool_call_id`/`is_error`
  （camelCase 公共 DTO；WireMessage 兼容 snake_case/camelCase 与旧响应），Chat 用纯函数按 assistant
  工具调用批次 FIFO 配对结果并渲染只读历史卡；content 为空的 assistant 不再产生空气泡，已配对 tool
  结果折叠进卡片，旧数据/孤立结果保留原气泡，重复 tool_call_id 不跨回合。历史卡显示工具名、
  参数/结果摘要与成功/失败/未完成（新增 `chat.tool_incomplete`，三语 key 106→107），无任何审批
  按钮；UI 测试 136→143。
  桌面入口已等待内嵌 SQLite/回环监听就绪（上限 10s，不等待外部网络）后创建真实
  `HttpChironClient` 并注入窗口；失败记录明确日志并降级静态壳。桌面支持 `CHIRON_OPENAI_API_KEY`/
  `CHIRON_OPENAI_MODEL`/可选 `CHIRON_OPENAI_BASE_URL` 和超时环境变量注入真实
  `OpenAiCompatibleProvider`；缺失时启动继续但 turns 返回 503，密钥不进 config.json/日志。
  受限工作区工具实现已下沉到 `chiron-engine::workspace`（桌面删除重复 tools.rs，桌面/CLI 共用同一
  Workspace/ToolRegistry；保留全部路径/大小/审批守卫，桌面单测 13 个迁入 engine，engine 测试 100→114、
  desktop 35→22）。桌面通过 `CHIRON_WORKSPACE_ROOT`（默认 `<data_dir>/workspace`）注入
  `list_files`/`read_file`（只读、免审批）与 `write_file`（requires_approval=true、原子写）；
  路径经 safe_join + canonicalize 防越界/symlink/junction，读取≤512KiB、写≤256KiB、列表限深度/条目/32KiB；
  工作区不可用时禁用工具但服务启动，不提供 shell/网络/删除工具。
  CLI `serve --workspace` 可复用同一工具集，未给时保持无工具；`health`/`migrate` 提供运维入口。
- **Web/wasm**：`chiron-web` 已接到真实的 gpui WebPlatform 启动链路，用同一套 `chiron-ui::AppShell`
  打开窗口，嵌入 IBM Plex Sans 与 CJK 回退字体；HTML 显示加载/失败状态，构建脚本与绑定名同步。
  Chrome 153 与 Edge 159 的 headless CDP smoke 已实际加载并渲染 AppShell（WebGPU，无脚本错误/404），
  报告与截图见 `reports/wasm-smoke.md`/`reports/wasm-smoke.png`；修复了 PowerShell 5.1 下构建脚本
  UTF-8 无 BOM 解析失败与加载提示常驻遮挡底栏两个问题。dev wasm 约 149.6MiB。
  release 构建也已实测并通过 browser smoke：wasm **18.716MiB**（较 dev −87.5%），产物合计 18.884MiB，
  构建耗时约 10m58s；修复了 PowerShell 单元素数组被按字符展开导致 `--release` 变成逐字符参数的错误，
  报告见 `reports/wasm-release-smoke.md`。Chrome/Edge 的 WebGPU 成功路径、截图与 dev 像素一致。
  Web 入口现从 `location.origin` 构造同源 `HttpChironClient` 并注入 `AppShell::with_client`；origin
  读取/配置/客户端构造失败时记录告警并退回静态壳。Chrome headless 在无网关静态服务器下验证 Home
  正常、Chat 显示本地化加载失败+重试、3 个资源 200、无 console 异常、无 storage/cookie token 写入；
  报告见 `reports/web-client-injection-smoke.md`。该 smoke 未连接真实网关，成功登录/会话/消息/SSE 未在浏览器实测。
  最新 UI/client 的 release 重建也已完成：wasm 24.067MiB（较上一轮 18.716MiB +28.6%），
  Chrome 153/Edge 159 无网关降级路径继续通过；另用临时同源代理 + 真实 gateway/SQLite（预置会话与
  user/assistant/tool 消息，无 provider）验证 bootstrap/sessions/messages 全 200、Home 最近会话与
  Chat 真实转录可见，报告见 `reports/wasm-release-v2-smoke.md`。该轮尚未在浏览器验证 run_turn/SSE/
  工具卡/审批/取消；同时发现长 assistant 消息在 Chat 中被单行裁切（随后修复）。
  随后用最新 release（wasm **24.126MiB**，增量构建 11.92s）与 `chiron-cli serve --web-dir` 原生
  同源托管完成 Chrome 153/Edge 159 的真实全链路 smoke：真实网关 + 本地 OpenAI-compatible stub
  （5 段 reasoning_content + 9 段 content 延迟流）→ 点击新建会话/输入/发送 → SSE thinking/text →
  run_turn 最终 638 字符 assistant（不含 thinking）；长无空格文本折成多行完整可见，0 console.error/
  exception/404，token 不进 storage/cookie/URL。报告见 `reports/browser-e2e-cli-smoke.md`；浏览器端
  工具调用/审批/edit/取消与失败重连仍未在此 smoke 覆盖（由 native 集成/状态单测覆盖）。
  随后用 `--workspace` 注入受限工具并配合带 tool_calls 的本地 OpenAI stub，完成 Chrome 153/Edge 159
  四个真实浏览器场景：Edit（修改参数后 write_file 写入 58B 编辑内容）、Reject（未写文件）、Approve
  （写入 32B）、Stop（cancelled 0/0，慢流被中止）；每浏览器 4 次 turns、3 次审批、1 次取消、0 console
  错误/异常/404，Token 用量 300/80 与最终取消 0/0 可见，工作区文件/DB/上游请求一致。报告见
  `reports/browser-e2e-tools-smoke.md`。该轮发现 gpui-platform_web 0.3.0 输入镜像在“整段共享前缀
  一次替换”时丢公共前缀（一次 `Input.insertText` 替换失败，逐键/先清空再输入可用），已在 engine 修复
  edit 审批后历史 tool_calls 仍保留原参数的一致性问题（事件仍保留原参数供审计）。随后把该 crate
  复制到 `rust/vendor/gpui_platform_web/` 打最小补丁：`[patch.crates-io]` 指向本地路径，仅把
  registry 源码中 `register_input` 的全值前后缀 diff 换成选区约束的纯 UTF-16 `diff_input`，不让公共
  前缀越过原选区左界、公共后缀越过右界，并保护代理对；保留 IME caret 锚定/回退与多字节语义。新增
  15 项 diff 单测（vendor 共 22 passed）。Chrome 153/Edge 159 以 release wasm（25,301,203 B / 24.13MiB）
  复跑原失败路径：Ctrl+A 后仅一次 `Input.insertText` 替换共享前缀 JSON，两浏览器均 POST `/approvals`
  200、工作区 edit.txt 写入 58B、回合 completed（300/80），各 28/28 项检查通过；报告见
  `reports/browser-e2e-input-fix.md`，补丁来源/许可证/维护说明见
  `rust/vendor/gpui_platform_web/PATCHES.md` 与 `THIRD_PARTY_NOTICES.md`。vendor 另加空 `[workspace]`
  便于独立测试，并把因 registry manifest 缺 path-only dev-deps 而上游原生测试无法编译的
  `glyph_cache`/`run_replacements` 收紧为仅 wasm。
  随后在 Chrome 153/Edge 159 复跑只读工具与已落库恢复（release wasm 仍是 25,301,203 B / 24.13MiB，真实
  CLI + 本地 stub）：一条 assistant 消息内 `list_files` + `read_file` 两个调用在两浏览器均显示两张工具卡
  与结果、无审批按钮/请求；刷新后经真实 bootstrap 与 GET sessions/messages 自动恢复同一会话的 5 条消息
  （user、空 content 的 assistant tool-call、tool、tool、assistant），刷新到重启之间没有重放回合；停止
  CLI 后用同一 data-dir/workspace 重启，从新 origin 重新 bootstrap 并恢复同样 5 条，随后发送新消息完成
  第二个文本回合（55/22）。两浏览器各 57/57 项检查，0 个 HTTP 4xx/5xx、0 console.error、0 未捕获异常；
  只读 DB 核对 1 会话/7 消息/2 completed 回合，工作区未变，报告见
  `reports/browser-e2e-persistence-smoke.md`。同时记录了限制：Token 用量只在内存，刷新/重启后清空；
  持久化 assistant tool-call 消息 content 为空，刷新后显示空“助手”气泡，工具名称/参数不回放（只有
  tool 结果保留；根因是网关消息投影/客户端消息 DTO 不携带 tool_calls）；同一条 assistant 消息的多个
  tool_calls 是顺序执行；等待审批时刷新未做运行时探索（网关无列出 pending approval 的 GET 路由，
  hydration 不恢复 SSE 临时审批卡）。
  随后用当前 UI/client/gateway 代码重建 release wasm（25,343,769 B / 24.17MiB）验证历史工具调用回放：
  Chrome 153 的 READ/WRITE/EDIT 三场景 116/116、Edge 159 的 READ 64/64 检查通过。READ 两个只读调用
  完成/刷新后为两张只读历史卡、无审批按钮；WRITE 批准后为唯一 write_file 历史卡且无按钮；EDIT 后
  历史卡参数为编辑后参数；完成后与刷新后均无空“助手”/重复工具气泡；0 个 HTTP 4xx/5xx、0 console.error、
  0 未捕获异常；turn/GET 响应与只读 SQLite 均只见白名单字段、无原始 metadata，报告见
  `reports/browser-e2e-history-smoke.md`。
- **契约校验**：修复 `:param`（如 `:1d`）非法参数名被放行的问题。
- **契约刷新**：以合并后的 `main` 重新提取，HTTP 路由 522 条（`/v1` 512 条）、desktop IPC 65 个
  （未映射 28 个）、前端 API 路径 197 条（未命中 30 条）、SSE 仍为 7 族；Rust 常量与测试已同步。
- **冗余清理**：删除只扫描已删除 docs/README 且无引用的 `scripts/doc_value_sweep.py`；修复
  `desktop-local/pyproject.toml` 的悬空 readme 字段、工具健康自检与几处失效文档引用。
  旧栈 B1 第一批引用清理完成：54 个 Go/Python/Electron/Vue/脚本/部署文件中的注释、说明与帮助文案
  移除/替换了已删除的 architecture/plan/ops-runbook/release-signing/desktop-local-contracts 文档引用，
  现仓库非 docs/reports 中该批路径零残留；仅注释/帮助文本变化，`go build -mod=mod ./...`、Python
  `py_compile`、编码守卫与 16 项 CI 门禁通过；另修复两份 report 历史日志的 UTF-8 BOM。
  B1 第二批清理了剩余项目级 README 引用（实际仅 `SkillsView.vue` 1 行注释需要更新，其余均为示例
  文件名/夹具/真实存在子文档；`.gitignore` 中残留 README 指代同步去掉），编码与门禁复检通过。
- **当前验证**：`cargo fmt --all -- --check` 通过；`cargo test --workspace` 790 passed / 0 failed；
  `cargo test --manifest-path vendor/gpui_platform_web/Cargo.toml --target-dir target` 22 passed /
  0 failed；
  `cargo clippy --workspace --all-targets -- -D warnings` 通过；
  `cargo check -p chiron-web --target wasm32-unknown-unknown` 通过；
  `cargo check -p chiron-client --target wasm32-unknown-unknown` 通过；
  `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` 通过；
  `scripts/extract_contracts.py --check` 与 `scripts/check_ci_gates.py` 通过；
  旧栈合并代码也已用 `go build -mod=mod ./...` 验证。
- **DSH 全量视觉重构（用户 2026-12-30 追加命令，进行中）**：保留 Chiron 品牌、桌面+Web 同时、
  全部页面真实实现并完整接线；执行跟踪与验收门槛见 `docs/dsh-visual-redesign.md`。第一波已完成
  DSH 静态色阶/语义主题/排版/圆角/间距/阴影/动效/布局 token（`dsh_tokens.rs`、`dsh_theme.rs`；
  111 个语义色、27 个排版角色）；旧 `ChironTheme` 23 字段与 `ThemeName` 兼容保留并由 DSH 主题
  映射派生（可访问性偏离见模块文档）；UI 测试 143→163。同步修复 `chiron-desktop` 首次 hydration
  的 Tokio runtime panic：新增 `ui_runtime.rs` 专用 runtime 包住 GPUI 事件循环，desktop 测试
  22→26；真实 debug 启动的 hydration `POST /v1/auth/session`/`GET /v1/sessions` 均 200、窗口标题
  Chiron、无 panic（真实窗口截图因 CUA 授权超时未取得）。第二波已完成基础组件/线性图标
  （Button/IconButton、Input/Textarea/Composer、DisclosureRow、
  CodeBlock、Menu、Modal、Tooltip、Badge、69 个内嵌 Lucide；新增 36 项测试，UI 199）与用户偏好
  持久化（SQLite schema v5，按 tenant+user 隔离）、会话重命名 `PATCH /v1/sessions/{id}` 的
  native/wasm client；CORS 预检补全 SSE 头。页面真实接线审计完成
  （`reports/dsh-page-wiring-audit.md`：16 页仅 0 页完整，Chat 1 条真实主链、Home/Settings 部分真实、
  13 页占位）。AppFrame/Shell/Chat 视觉迁移、偏好/会话 UI 接入、全部页面真实后端与接线、最终
  视觉/桌面验收尚未完成。
- **尚未达到 M1/M2 出口**：Chat 已支持 text 增量、工具/审批/停止、edit 参数编辑与桌面受限工作区
  工具、thinking 过程展示与最终 Token 用量，但尚无生产级更多工具（shell/Git/网络等未做）、Markdown/附件；
  thinking 不落库；长消息换行/流式 thinking 已在最新 release 的 Chrome/Edge 验证，但尚未在真实桌面
  窗口做视觉/IME 验收；审批票据/active 占用仅进程内不跨进程协调；
  旧回合 metadata 缺失时有损回退；回合 HTTP 响应仍阻塞完成，SSE 终态以最终响应为准。
  Chat 默认 30s 请求超时小于网关 300s 回合超时，长回合需显式调大或改流式。
  尚未用真实外部 LLM 端点测试，只有本地 OpenAI SSE stub 经真实 provider/gateway 的端到端测试；
  Web 浏览器端已用真实网关验证同源 bootstrap/会话/消息、run_turn/SSE text+thinking/长消息换行/
  工具卡/Approval/Reject/Edit/Stop 与 Token 用量（Chrome/Edge，最新 release 24.17MiB）；整段替换
  输入镜像缺陷已由本地 vendored patch 修复并在两浏览器回归（局部选区/插入/删除/IME 形状/中文/emoji
  由 15 项原生单测覆盖），但升级 gpui 或 gpui-kit 时该 `0.3.0` 补丁可能失效，须评估上游版本并重跑
  回归；已在 Chrome/Edge 验证 `list_files`+`read_file` 只读工具、刷新/重启恢复与历史工具卡（名称/
  参数/结果回放，空气泡与重复工具气泡已修复），但 Token 用量不持久化，历史卡只读、不恢复待审批，
  待审批中刷新/重启恢复、并行工具执行、审批超时/重试、等待审批时取消与断流重连尚未验证；工具
  参数/结果仍全量进入消息 API/客户端，只在 UI 摘要截断；一次探索性运行曾见
  账号头短暂空白、正式 Chrome/Edge 重跑未复现，原因未定位；CLI 已用 `--web-dir` 原生托管 dist，
  并通过 `--workspace` 复用引擎工具集（本地 OpenAI stub 经真实 CLI 的 write_file 审批 E2E 已过），
  但仅实现 serve/migrate/health
  （无 start/stop/status/import-legacy；根内符号链接视为可信部署内容），
  非回环部署受本地引导闸门限制；Firefox/Safari、真实窗口/IME/高 DPI 人工验收、旧栈分批删除仍未完成。
  登录失败限流仅在进程内、每个 AppState 一份，多实例/重启不共享且无全局 IP 限流；同一 NAT/反代出口
  共享 identifier 桶，取不到 peer 时退化为 identifier-only，随机 identifier 仍可触发 Argon2 CPU
  成本；旧 bcrypt 兼容已支持 `$2a$`/`$2b$`/`$2y$`，升级是尽力写入（失败保留旧摘要、下次重试；SQLite
  与并发改密仍有极小 TOCTOU），bcrypt 耗时随摘要 cost 与 Argon2id 不同且只使用口令前 72 字节；
  令牌轮换尚未实现。

---

## 2. 背景与现状

### 2.1 旧栈形态

```
Electron 壳 (frontend-vue/electron, 40+ cjs 模块)
  ├─ Go 网关 chiron.exe（唯一业务入口，496 条路由，475 条 /v1）
  ├─ Python 引擎 python-engine（Agent/工具/知识库/记忆，134k 行）
  ├─ PageIndex 服务（文档索引/检索）
  ├─ Xerj（可选代码检索）
  └─ 本地数据栈（embedded PostgreSQL + bundled Redis）

团队 Web：浏览器 → TLS/反代 → Go 网关 → Python 引擎 + PostgreSQL + Redis
```

### 2.2 旧栈规模（2026-12-29 实测统计）

| 部分 | 规模 | 备注 |
| --- | --- | --- |
| Go 网关（`internal/` + `cmd/`） | 145,222 行 `*.go` | 496 条 HTTP 路由、SSE 7 族、bcrypt cost 12 |
| Python 引擎（`python-engine/app`） | 134,466 行 `*.py` | Agent 循环、工具、知识库、记忆、插件、影子工作区 |
| PageIndex 服务 | 2,918 行 `*.py` | 文档索引与检索 |
| Vue/TS 前端（`frontend-vue/src`） | 58,676 行，649 个文件 | 34 个页面路由 + 14 个管理后台子路由 |
| Electron 壳（`frontend-vue/electron`） | `main.cjs` 4,453 行、`preload.cjs` 460 行、`supervisor.cjs` 211 行 | 54 个 `desktop:*` IPC（23 个未映射到 preload 方法名），54 个 cjs 测试 |
| 数据库迁移 | 27 个 Alembic 版本 | 单一 head |
| 合计 | ≈ 34.6 万行 | 不含配置、脚本、构建产物 |

### 2.3 `gpui-kit` 分支既有进度

| 项 | 状态 |
| --- | --- |
| Rust workspace（edition 2024，rustc 1.100.1） | `rust/Cargo.toml` 5 个成员：`chiron-contract` / `chiron-desktop` / `chiron-engine` / `chiron-gateway` / `chiron-web` |
| `chiron-contract` | 内嵌并校验 5 份 `contracts/*.json`；2 测试通过 |
| `chiron-gateway` | axum 0.8 骨架：`/healthz`、`/v1/events` SSE（广播+心跳）、`/v1/auth/session` 501 占位；8 单测 + 9 集成测试通过 |
| `chiron-engine` | SSE 事件契约模型/校验/TerminalTracker/error/approval；37 测试 + 1 doctest 通过 |
| `chiron-desktop` | `gpui-kit 1.0.0` 最小 hello 窗口 + `config` 模块（环境变量、原子写、校验）；4 测试通过 |
| `chiron-web` | wasm 入口占位；`cargo check --target wasm32-unknown-unknown` 通过 |
| CI | `.github/workflows/rust.yml`（fmt/clippy/test/wasm check，尚未在真实 runner 实跑） |
| 构建实测 | 冷 `cargo check` ≈ 2m48s；含 WebView 的增量 `cargo build` ≈ 2m27s；独立 target 的 wasm check ≈ 2m25s |
| 上限约束 | `gpui-kit` 默认 features 含 `web-threads`（需 nightly），wasm 必须 `default-features = false`；Windows 上 WebView2 覆盖其边界内 GPUI 内容，不能把 GPUI overlay 画在页面之上，只能独立窗口/Popup |

### 2.4 旧栈的主要问题

- **启动与内存开销**：Electron（Chromium 多进程）+ Go + Python + PG + Redis + PageIndex 进程树大，
  冷启动、安装体积、常驻内存都受限于运行时而非产品逻辑。
- **跨语言链路过长**：UI → Go → Python 的 HTTP/JSON/SSE 多次序列化与转发；工具调用与事件扇出
  的本地开销叠加。
- **UI 能力老化**：Vue + Ant Design Vue + 自研工作台无法充分利用 GPU 的原生虚拟化、编辑器、
  Dock 与无障碍能力；长转录与大文件场景受 DOM/Markdown 重解析限制。
- **维护面过大**：5 种语言（JS/TS、Go、Python、C、PowerShell）与 3 套依赖体系并行。

### 2.5 `gpui-kit 1.2.0` 带来的新机会（2026-12-28 发布）

- 1.2 将 **Editor** 补全为完整代码编辑器：`SignatureHelpProvider`、重命名、snippet 展开、正则搜索替换
  （`$1`/`$name`/`$0`/`$$`）、多光标 occurrences、行操作（移动/复制/删除/切换注释）、`DocumentHighlight`、
  括号配对高亮、inlay hint 颜色、`EditorState::replace_ranges` 原子编辑、Windows/Linux `Ctrl+Shift+Z` 重做。
- **图表**新增 `RadialBarChart`、`ScatterChart`、`CandlestickChart`（价格线、y 轴域/刻度/格式），
  加上既有折线/面积/柱状/饼图等，可替代 ECharts。
- **DataTable** 单元格范围选择与 Tab 分隔复制、`fill_column`、`Select`/`Combobox`/`List` 可变行高、
  `DiffHunkSeparator::None`、`DiffAnnotation::full_width`。
- **键盘/无障碍**：Windows/Linux 上 `Alt`/`F10` 进 `AppMenuBar`、菜单/Select 首字母高亮、Home/End、
  `NumberInput` PageUp/Down、辅助技术设置 Input/Textarea/Editor 光标选区、`Rating`/`ToggleGroup`
  单 tab stop、`Inspector` 无障碍树与焦点顺序。
- **性能**（官方 release notes 公布）：纯文本搜索指令数减少 71%–88%（无匹配 97%）；9 MB 文件软换行
  0.05–0.06s（原 12–16s）；1MB 非 ASCII 单行每键 40ms（原 1972ms）；1.4MB 文本换字体首帧 12ms
  （原 3.2s）；`syntect` 单字母增量解析 0.85ms（原 94ms）；软换行关闭时无逐行 wrap 数据；折叠只访问
  编辑附近节点；常显滚动条空闲不重绘；GPUI Fast 0.1.25 在 Windows 上更早呈现 key repeat、多线程
  shaping、每帧分配更少。
- `gpui-kit` 1.x 承诺其自身公共 API 语义化稳定；默认后端官方 GPUI 0.3.0，可选 `gpui-fast`（0.1.25）。

---

## 3. 产品目标、范围与非目标

### 3.1 目标

| 编号 | 目标 | 衡量 |
| --- | --- | --- |
| G1 | 全栈 Rust：桌面、网关、引擎、存储访问、插件/工具、平台能力均用 Rust 实现 | 最终仓库不再含 Go/Python/JS 运行时业务代码；仅少数构建/发布/验证脚本 |
| G2 | 性能 1000%：本地可控指标相对旧版 ≥10× 或达到绝对上限 | §4 指标表与基准报告，CI 回归门禁 |
| G3 | 以 `gpui-kit 1.2.0` 全面重设计前端，体验不低于旧版并显著提升 | §7 设计 + 页面矩阵；逐页 parity 清单 |
| G4 | 功能 parity：桌面端全部核心能力 + 团队 Web 能力 | 旧路由/功能对照表逐项验收；数据可迁移 |
| G5 | 分批移除旧栈：不长期并行维护两套实现 | §11 删除批次完成、CI 绿、无残留引用 |
| G6 | 安全与兼容：数据迁移、凭据、权限、审计、更新链不退化 | §10 安全清单 + 迁移干跑/回滚演练 |

### 3.2 范围

- **桌面端（第一优先，Windows）**：原生窗口、单实例、托盘、全局快捷键、通知、quick-ask 小窗、
  DPAPI 令牌、Windows Hello/2FA、自动更新、安装器（NSIS/自研）、高 DPI、中文 IME、RTL。
- **桌面内嵌栈**：进程内网关（兼容 HTTP/SSE 对外接口）、Agent 引擎、本地存储/SQLite、事件总线、
  文件系统/Git、终端与工作台、文档预览。
- **团队模式**：Rust 网关 + Rust 引擎独立部署（PostgreSQL 权威、Redis 可选）、TLS/反代、多租户/RBAC、
  审计、配额、IM 机器人、市场。
- **Web 客户端**：`chiron-web` 用 `gpui-kit` wasm 构建并复用 `chiron-ui`，由网关静态托管。
- **CLI / ACP**：`chiron-cli`、`chiron-acp` 的 Rust 实现，替换 `cmd/chiron*`。
- **旧栈移除**：Electron/Vue/Go/Python 及其测试、构建、打包、文档与冗余注释的**分批删除**。

### 3.3 非目标

- 公有 SaaS 多租户、HA 编排、不可信第三方代码执行市场（沿用旧 README「范围与非目标」）。
- 不修改上游 LLM 生成速度、不承诺外部网络延迟改善；这些指标不做 10× 承诺（见 §4.5）。
- 不追求跨平台操作系统首发覆盖：Windows 优先，macOS/Linux 在 M6 跟进。
- 不引入新的外部数据库/中间件品类（沿用 PostgreSQL，桌面本地见 D-1）。
- 规划阶段曾约束不实施代码；现进入实施阶段，代码与依赖变更按里程碑推进
  （`gpui-kit` 已升级并固定 `=1.2.0`，SQLite 存储路径已进入实现）。

---

## 4. 性能目标：1000% 的量化定义

### 4.1 口径

「性能提升 1000%」在本 PRD 中定义为：**在 M1 冻结的基准报告上，§4.2 中标记「≤1/10」的指标相对旧版
实测基线达到至少 10 倍改善**；无上界的指标（帧率、并发、吞吐）以绝对目标 + 「无掉帧/无本地瓶颈」
衡量。测量必须同机、同数据集、同操作脚本，结果写入 `reports/perf-*.json`，每次发布对比并在 CI
做回归告警（>5% 回归拦截）。

旧版基线尚未实测；M1 第一周完成基线脚本与首次采集，若某项基线本身已接近理论上限（例如旧版某处
0.3ms），该项改为「不低于旧版 + 绝对上限达标」并在报告中说明，不计入 10× 加权。

### 4.2 指标表（目标值）

| 维度 | 指标（测量方法） | 旧版基线 | 新目标 | 倍率性质 |
| --- | --- | --- | --- | --- |
| 启动 | 桌面冷启动：进程创建 → 主窗口首帧可交互（`tracing` 打点 + 外部计时） | M1 实测（Electron 多进程 + 本地栈，预期秒级到十秒级） | **≤1.5s** | ≤1/10 |
| 启动 | 热启动/唤起窗口：第二次启动到窗口可交互 | M1 实测 | **≤300ms** | ≤1/10 |
| 资源 | 稳态常驻内存：空载 + 打开 1 个会话，整棵进程树 RSS 之和 | M1 实测（含 Electron/Go/Python/PG/Redis） | **≤150MB** 总进程树 | ≤1/10 目标（基线校准） |
| 资源 | 常驻进程数 | M1 实测（Electron main/renderer/gpu/utility + 网关 + 引擎 + PG + Redis + PageIndex，预期 ≥8） | **1 个可执行进程**（内嵌 tokio 线程） | 绝对值 / ≥8× |
| 资源 | 空闲 CPU 占用（无流式回合、窗口在前台） | M1 实测 | **≤0.5% 单核** | 绝对值 |
| 包体 | Windows 安装包体积 | M1 实测（Electron 产物） | **≤40MB**，且较旧版下降 ≥80% | 目标 ≥10×（基线校准） |
| 包体 | 安装耗时 / 增量升级包大小 | M1 实测 | **≤15s / ≤10MB** | ≥10× 目标 |
| 渲染 | 页面切换（Chat ↔ Workbench ↔ 设置）到首帧 | M1 实测（旧 Vue 路由切换 + 数据加载） | **P99 ≤16ms** | ≤1/10 |
| 渲染 | 10,000 条消息、~50MB 转录滚动 | M1 实测 | **120 FPS 稳定，P99 帧耗时 ≤8.3ms** | 绝对上限 |
| 渲染 | 流式 token 追加（含 Markdown 增量渲染 + 自动贴底） | M1 实测 | **单帧 ≤2ms，P99 帧 ≤8.3ms，无累积延迟** | 绝对上限 + ≤1/10 本地开销 |
| 编辑 | 打开 10MB / 200K 行文件到可编辑 | M1 实测 | **≤300ms** | ≤1/10 目标 |
| 编辑 | 单键输入（200K 行 + syntect 高亮） | M1 实测 | **P99 ≤8ms**（`gpui-kit` 1.2 syntect 增量解析 0.85ms 支撑） | 绝对上限 |
| 编辑 | 10MB 文件文本搜索（有/无匹配） | M1 实测 | **≤50ms**（利用 1.2 搜索优化） | ≤1/10 目标 |
| 表格 | 1,000,000 行 DataTable 虚拟滚动 / 排序 | M1 实测 | **120 FPS / 排序 ≤300ms** | 绝对上限 |
| 网关 | 单机 8 核回环 `GET /v1/healthz` 吞吐与延迟 | M1 实测（旧 Go 网关） | **≥50k RPS，P99 ≤2ms** | 吞吐 ≥10× 旧基线（基线校准） |
| 网关 | 1 个事件源 → 1,000 订阅者扇出延迟 | M1 实测 | **P99 ≤5ms**（进程内 ≤1ms） | ≤1/10 |
| 网关 | 并发 SSE 连接 | M1 实测 | **≥10,000** | 绝对目标 |
| 引擎 | Agent 工具调度本地开销（mock LLM 零延迟） | M1 实测（Go→Python HTTP+JSON 往返） | **P99 ≤2ms** | ≤1/10 |
| 引擎 | token 流从引擎到 UI 首字节额外延迟 | M1 实测 | **P99 ≤1ms**（进程内通道） | ≤1/10 |
| 存储 | 会话消息落库 P99 / 会话分页 P99 | M1 实测 | **≤5ms / ≤20ms** | 绝对目标 |
| 开发 | 增量 `cargo check`（sccache 命中）/ CI 全流程 | 冷 check 2m48s（M0 实测） | **增量 ≤10s / CI ≤15min** | 工程效率 |

> 说明：表中未填数值的「旧版基线」必须由 M1 实测补齐；任何目标值的最终版本以 `reports/perf-baseline.md`
> 审核通过为准，PRD 允许在基线显著偏离预期时按「≥10× 相对改善」原则重算绝对阈值。

### 4.3 达成路径（技术手段）

| 手段 | 对应指标 |
| --- | --- |
| 去掉 Electron/Chromium/Node 运行时，GPUI 原生 GPU 渲染 | 启动、内存、包体、渲染、进程数 |
| 桌面单进程内嵌网关/引擎/store，tokio 多线程；UI 与服务间用进程内 channel/trait 调用，不再走 HTTP/JSON/SSE | 启动、工具调度、token 额外延迟、内存 |
| 桌面本地存储用内嵌 SQLite（WAL、prepared statements、批量写、FTS5），无独立数据库进程 | 启动、内存、存储 P99、进程数 |
| 流式渲染分片 + 每帧合并：`MessageScroller` 虚拟化、Markdown 增量渲染、仅重建脏 entity | 流式帧耗时、长转录滚动 |
| 大文件/大表格：gpui-kit 的 `Editor`（tree-sitter 增量）、`DataTable`/`virtual_list`、软换行优化 | 编辑、表格 |
| 零拷贝/少分配：`Arc<str>`、`Bytes`、借用解析、避免每帧分配；release 配置 `lto = "fat"`、`codegen-units = 1`、`strip = true`、`panic = "abort"` | 渲染、启动、包体 |
| 启动懒加载：窗口首帧不等网关/引擎全量初始化；tokio 后台预热 provider、数据库连接与技能索引 | 冷启动 |
| 网关/引擎同进程共享事件总线（`broadcast`/`watch`），SSE 只为团队模式与外部客户端保留 | 扇出延迟、并发 SSE |
| 网络复用：LLM/HTTP 连接池（HTTP/2）、流式解析、背压与帧节流；上游与 UI 之间不做整包 JSON 转发 | token 额外延迟、内存 |
| 基准与回归：`criterion` + `chiron-bench` 二进制 + 端到端 perf 脚本；CI 每次 PR 对比基线 >5% 告警 | 全部 |
| 构建提速：`sccache`、`cargo-nextest`、workspace 依赖收敛（`cargo machete`/`cargo hakari` 评估） | 开发指标 |

### 4.4 基准与回归体系

- `rust/crates/chiron-bench`（或 `rust/benches`）：criterion 微基准（事件序列化、SSE 编解码、SQLite 写入、
  Markdown 解析、工具调度、事件扇出）；`--save-baseline` / `--baseline` 对比。
- `scripts/perf/`（最终仅保留精简 Python/PowerShell 脚本，见 §11.4）：端到端采集（冷/热启动、RSS、
  页面切换、滚动帧、大文件、安装包大小、安装/升级耗时），输出 `reports/perf-<version>-<date>.json`。
- CI：`rust.yml` 增加 `cargo nextest`（或 `cargo test`）、基准 smoke（夜间或发布前跑全量）、perf 对比
  阈值检查；性能回归 >5% 或关键阈值不达标阻断发布。
- 每里程碑出口附一份性能报告；M7 发布「旧版 vs Rust 版」对照报告。

### 4.5 诚实边界

- **10× 不适用于上游 LLM 生成速度、外部 API 往返与用户网络**。对这类端到端指标，承诺是
  「本地栈引入的额外开销 ≤5% 或 ≤1ms 级」，并在报告中拆分本地开销与上游耗时。
- 新版首帧/首次索引可能因首次建库与导入旧数据慢于稳态；指标以稳态为准，冷迁移单独测量。
- GPU 驱动显存不计入 RSS 目标；发布时注明测量口径（任务管理器/`Get-Counter`/`typeperf`）。

---

## 5. 总体架构

### 5.1 目标形态

```
┌──────────────────────────── Chiron Desktop（单进程可执行） ────────────────────────────┐
│  GPUI main thread（gpui-kit 1.2.0：窗口 / Dock / Editor / DataTable / Markdown / Chart） │
│        │ 进程内 channel / 共享 Entity / 订阅（不走 HTTP/SSE）                              │
│  tokio runtime（多线程）                                                               │
│   ├─ chiron-gateway（axum router，可绑定回环用于兼容/自动化）                          │
│   ├─ chiron-engine（Agent 循环、Provider、工具、子 Agent、压缩、记忆、知识、插件、影子）  │
│   ├─ chiron-store（SQLite 本地库；本地文件/对象存储；迁移）                             │
│   ├─ chiron-platform（DPAPI、托盘、快捷键、通知、单实例、更新、路径守卫、WebView 弹窗）    │
│   └─ event bus（tokio::sync::broadcast / watch；按会话/主题过滤）                        │
└────────────────────────────────────────────────────────────────────────────────────────┘

团队模式：chiron-server（同一 Rust 库：gateway + engine）
  浏览器（chiron-web wasm UI）── TLS/反代 ──► chiron-server ──► PostgreSQL
                                                └─ 可选 Redis（多副本/限流/队列）
```

### 5.2 请求路径（桌面，新）

1. `chiron-ui` 交互 → 组件 Action → `chiron-client`（进程内 trait / command channel）。
2. `chiron-engine` 运行回合：选模型 → 流式 LLM → 工具调用 → 审批/沙箱执行 → 回灌上下文。
3. 事件（`run_event` 等 7 族）经进程内广播直接进入 UI 状态；`chiron-store` 异步持久化，UI 不等待落库。
4. 同时 `chiron-gateway` 保留等价 HTTP/SSE 接口（回环），用于旧客户端兼容、自动化测试、团队模式。

### 5.3 团队模式

- 同一 `chiron-gateway` 路由与 `chiron-engine` 引擎编译为服务二进制 `chiron-server`（或两个二进制，
  默认合一，可拆分）；PostgreSQL 为权威存储；Redis 可选（仅多副本需要）。
- 兼容旧 HTTP 契约（496 条路由分期实现、SSE 7 族、`contracts/` 为事实源），支持反代灰度切流。
- `chiron-web`（wasm）由网关静态托管，取代旧 Vue SPA。

### 5.4 数据存储（决策 D-1，推荐 A）

- **推荐 A（桌面 SQLite + 团队 PostgreSQL）**：`chiron-store` 定义领域仓储 trait，两个后端 feature
  （`sqlite` 桌面默认，`postgres` 服务默认）。桌面无外部服务、单进程、启动毫秒级、WAL + FTS5；
  团队模式 PostgreSQL 16+ 复用旧 schema 语义（现有 27 个 Alembic 版本的等价迁移用 sqlx migrations
  重写）。旧本地 PG 数据由 `chiron-migrate` 工具导出 → 导入 SQLite（干跑 + 校验 + 回滚）。
- **备选 B（桌面继续内嵌 PostgreSQL + Redis）**：兼容性最好，但多进程、启动慢、包体大，直接违背
  §4 的启动/内存/进程数目标；仅作为迁移过渡期的只读导入源，不作目标形态。
- Redis：桌面移除；团队模式保留为可选依赖（多副本队列/限流/扇出），单副本部署可用进程内实现。
- 向量/全文检索：SQLite FTS5 + `sqlite-vec`（或 `hnsw_rs`）作为本地知识/记忆检索；团队 PostgreSQL
  对应 tsvector/pgvector；PageIndex 文档管线短期仍由 Python sidecar 提供，M4 起用 Rust 解析 + 本地
  嵌入（`ort`/candle/fastembed-rs）替代。

---

## 6. 技术栈与依赖

### 6.1 `gpui-kit 1.2.0` 配置

```toml
# rust/Cargo.toml（M1 目标配置；当前工作区已固定 =1.2.0，features 仍按需收敛）
gpui-kit = { version = "=1.2.0", default-features = false, features = [
  "gpui-pre",        # 官方 GPUI 0.3.0，先稳定；gpui-fast 见 D-2 基准对比
  "component", "assets", "syntect", "decimal",
  "tree-sitter", "tree-sitter-rust", "tree-sitter-python", "tree-sitter-javascript",
  "tree-sitter-typescript", "tree-sitter-tsx", "tree-sitter-json", "tree-sitter-markdown",
] }
```

- 版本 pin `=1.2.0`；升级 gpui-kit 需单独 PR + 回归 + 性能对比。
- `gpui-fast`（GPUI Fast 0.1.25）作为 D-2 的 A/B 对象：先在同一 UI 上切换 feature 做启动帧耗时/渲染
  基准；若 ≥10% 改善且稳定，则桌面切 `gpui-fast`，保留 `gpui-pre` 一键回退。
- 开发/测试 features：`inspector`（dev 构建/调试）、`test-support`、`driver`（UI 集成测试与自动化）；
  release 不含。
- `chiron-web`：`default-features = false`，不启用 `web-threads`（stable 工具链），M6 用
  `wasm-bindgen` 与 `gpui_platform_web`；需 spike 验证 `gpui-fast` 在 wasm 的可用性。
- 不集成 `gpui-shell`（JS 扩展宿主）除非后期决定支持脚本插件（会引入 JS 运行时，与「全栈 Rust」冲突）。

### 6.2 关键 crate（拟）

| 域 | crate | 用途 |
| --- | --- | --- |
| 异步/HTTP | `tokio`、`axum 0.8`、`tower-http`、`hyper` | 网关、进程内服务、静态资源 |
| HTTP 客户端 | `reqwest`（rustls）或 `hyper` + `rustls` | LLM Provider、PageIndex sidecar、更新 |
| 序列化 | `serde`、`serde_json`（可选 `simd-json` 热点评估） | 契约、SSE、配置 |
| 存储 | `sqlx`（sqlite/postgres）或 `rusqlite` + `deadpool`；`sqlx::migrate!` | 桌面/团队存储与迁移 |
| 缓存/队列 | `tokio::sync` 进程内；团队 `redis`/`deadpool-redis`（可选） | 事件、限流、队列 |
| 鉴权 | `jsonwebtoken`、`argon2`/`bcrypt`（兼容旧哈希）、`totp-rs` | JWT、密码、2FA |
| 系统平台 | `windows`、`tray-icon`、`global-hotkey`、`single-instance`、`notify`、`auto-launch` | 窗口/托盘/快捷键/单实例/通知/自启 |
| 终端 | `alacritty_terminal`（或 `wezterm-term`）+ `portable-pty` + 自研 GPUI 渲染 | 内置终端 |
| 文件/Git | `git2`、`ignore`、`grep-searcher`、`notify`、`similar` | 工作台 Git、搜索、文件监听、diff |
| 文档/解析 | `pulldown-cmark`（与 gpui-kit Markdown 对齐）、`pdf-extract`/`lopdf`、`ort`/`fastembed`（M4 评估） | 知识库、PDF、嵌入 |
| 可观测 | `tracing`、`tracing-subscriber`、`tracing-appender`、`metrics` | 日志/指标 |
| 测试 | `cargo-nextest`、`insta`、`criterion`、`gpui-kit` driver/test-support、`proptest` | 单测/快照/基准/UI 测试 |
| 构建 | `cargo-deny`、`cargo-machete`、`cargo-audit`、`sccache` | 合规、未用依赖、审计、加速 |

注意：`tree-sitter` 需与 gpui-kit 1.2 使用的 **0.27** 对齐（直接依赖或仅用 gpui-kit 重导出）。

### 6.3 工具链与构建配置

- `rust-toolchain.toml` 固定 `1.100.1`（styling 保持一致；gpui-kit 1.2 兼容）。
- release profile：`lto = "fat"`、`codegen-units = 1`、`strip = "symbols"`、`panic = "abort"`（gpui-kit
  兼容性 M1 验证）、`opt-level = 3`；dev：`[profile.dev.package."*"] opt-level = 2` 降低交互延迟。
- CI 安装 `sccache`、`cargo-nextest`；缓存 Cargo registry/target。

---

## 7. 前端体验重设计（发挥 gpui-kit 1.2.0）

### 7.1 设计原则与品牌

- **品牌**：延续 Chiron 名称与现有 logo（`assets/chiron-logo-detail.svg`）；「精准、克制、为长时间
  高强度工作设计」；默认跟随系统明/暗，另提供内置 Chiron 品牌主题（基于 gpui-kit `Theme` token）
  与 gpui-kit 1.2 的 30+ 预设主题（Catppuccin、Tokyo Night、Gruvbox、Solarized、macOS Classic 等）。
- **字体**：沿用 Geist Variable（UI）+ 等宽字体（代码/终端/数据）；`rem` 缩放贯穿组件（gpui-kit 1.2
  `Switch` 等随 rem 缩放）。
- **图标**：gpui-kit `assets` 内置 Lucide（与旧 `@lucide/vue` 同族），自有图标走 `IconName` 扩展。
- **层级**：GPU 原生不依赖 DOM；视觉密度分「舒适/紧凑」；所有面板可折叠、可序列化、可恢复。
- **设计系统落地**：`chiron-ui` 定义 tokens（颜色/间距/圆角/字号阶梯/动效时长/z-index 层级/焦点环），
  旧前端 `check-z-index-tokens`、`check-theme-token-contract`、`check-theme-token-parity`、
  `check-motion-tokens`、`check-font-size-ratchet`、`check-i18n-*`、`check-a11y`、
  `check-transcript-scroll`、`check-rtl-logical` 等价为 Rust 单测/守卫（§7.9）。

### 7.2 应用壳层布局

```
┌ TitleBar（自定义标题栏 / 窗口拖拽 / 工作区切换 / 全局搜索入口 / 窗口按钮）──────────────┐
│ AppMenuBar（Alt/F10 可达；文件/编辑/视图/会话/帮助；本地化）                          │
├──────────┬───────────────────────────────────────────────┬─────────────┤
│ Sidebar  │  TabBar（多标签、拖动重排、落点线、溢出菜单、拖到 Dock）       │ Inspector/设置 │
│ 分组导航  │  ┌──────────── Dock 布局（分割、嵌套、侧边/底部 dock、持久化）┐ │  Sheet/Panel │
│ 可折叠    │  │  主内容（Chat / Workbench / 各业务页）                    │ │  上下文感知   │
│          │  └───────────────────────────────────────────────────────┘ │              │
├──────────┴───────────────────────────────────────────────┴─────────────┤
│ StatusBar（连接/模型/回合状态/上下文用量/后台任务/权限模式/通知铃）                    │
└──────────────────────────────────────────────────────────────────────┘
浮层：Command Palette（Ctrl+K / Ctrl+Shift+P）、Dialog、AlertDialog（危险操作 ok_variant(Danger)）、
Sheet、Popover、HoverCard、Tooltip、Notification（每项可设 timeout / closable）、Context Menu。
```

- **Command Palette**：gpui-kit `Command` + `Select`/`List`（1.2 首字母高亮、Home/End、匹配高亮）；
  收录全部页面跳转、会话切换、新建会话、切换模型/主题/语言、打开工作台面板、执行 Git 操作、设置项。
- **Dock**：gpui-kit `Dock`（1.1 起支持底部 dock、tab 变体、溢出菜单；可序列化恢复；嵌套分割）；
  工作台是 Dock 的最大受益者，Chat 亦可左会话列表/右检查器/底终端。
- **Inspector 模式**（dev/诊断）：gpui-kit `Inspector` 无障碍树/焦点顺序/元素拾取，仅 debug/诊断构建。

### 7.3 页面矩阵（旧路由 → 新设计）

| 旧路由/页面 | 新模块（`chiron-ui`） | 主要 gpui-kit 组件 | 亮点（1.2 特性） |
| --- | --- | --- | --- |
| `/` Home | Home 仪表盘 | Chart（Line/Area/Bar/Pie/RadialBar/Scatter）、Card、DataTable、Command | 用量/活跃度/最近会话/系统监控（原生图表，替代 ECharts） |
| `/chat` Chat | Chat 主页面 | `MessageScroller`、`TextView` Markdown/HTML、`Bubble`、`Collapsible`、`Tag`、`Checkbox`、`AlertDialog`、`Editor` 代码块、`Attachment` | 流式 Markdown、任务清单可勾选（`on_task_toggle`）、代码高亮/选区、审批确认（1.2 `ok_variant(Danger)`）、`MessageScroller::scroll_to_offset` |
| `/chat` 内 会话列表/搜索 | Session Sidebar | `List`/`searchable_list`（可变行高、多选、虚拟化）、`Select`、`Popover` | 千级会话虚拟滚动、首字母快速定位、多选批量操作 |
| 会话地图（`views/sessionmap`） | SessionMap 画布 | 自研 Canvas 节点图 + `Popover`/`HoverCard`/`Command`/缩放控件 | 分支/子 Agent/压缩点/HITL 审批可视化（替代 Vue Flow；键盘可达节点） |
| `/welcome` Welcome | Onboarding 向导 | `Stepper`、`Form`+字段错误态、`Select`/`Combobox`（可变行高）、`Notification` | 配置模型 → 连通性 → 可选能力 → 第一条消息 |
| `/login` `/invite/:token` `/change-password` | Auth 流程 | `Form`、`OtpInput`、`Input`、`Button`、`Alert` | 键盘全通、错误态、2FA |
| `/agents` Agents | Agent Profiles | `DataTable`（多选、单元格复制、列宽持久）、`Form`、`Dialog`、`Tag` | 批量启停、复制提示词/配置（1.2 单元格范围复制） |
| `/skills` Skills | 技能 | `Tree`/`searchable_list`、`Markdown`（TextView）、`Collapsible`、`Form` | 技能树多选、文档预览、参数表单 |
| `/plugins` Plugins | MCP/插件 | `Setting`、`Switch`、`List`、`StatusBar`、`Notification` | 搜索清除按钮、开关随 rem 缩放、连接状态 |
| `/knowledge` `/knowledge/:id` `/knowledge/settings` | 知识库 | `DataTable`、`Progress`、`Tree`、`TextView`、`Upload`/`Attachment`、`Diff`（索引变更） | 百万行文档表格、索引进度、分块预览、搜索高亮 |
| `/memory` Memory | 记忆 | `DataTable`、`Tag`、`Dialog`、`Setting`、`Chart`（记忆分布） | 冲突裁决、批量整理、分类筛选 |
| `/market` Market | 市场 | `GridLayout`（可拖拽/缩放卡片）、`Carousel`、`SearchableList`、`Tag`、`Sheet` | 卡片式市场、详情 Sheet、筛选 |
| `/media` Media | 媒体库 | `GridLayout`、`Image`、`Attachment`、`Popover`、`Sheet`、WebView2 popup（PDF/Office） | 缩略图网格虚拟化、预览 |
| `/notifications` | 通知中心 | `List`、`Notification`（closable/timeout）、`Command`、`Badge` | 全部已读、按类型过滤 |
| `/billing` `/billing/prices` | 用量与价格 | `Chart`（RadialBar/Scatter/Candlestick 等）、`DataTable`（单元格复制）、`Filter`/`Select` | 原生图表替代 ECharts；价格表可复制 |
| `/models` + Admin `/admin/providers` | 模型与 Provider | `DataTable`、`Form`、`Select`、`Dialog`、`Switch`、`Tag` | 密钥池管理、连通性测试、模型能力矩阵 |
| `/profile` `/api-keys` | 个人资料/API Key | `Form`、`DataTable`、`AlertDialog`（危险确认） | 2FA/Windows Hello、密钥一次性展示 |
| 管理后台 `/admin/monitor`（overview/performance/queue/cache） | 监控中心 | `Chart`（实时折线/面积/柱状/散点）、`DataTable`、`Progress`、`Tabs`/`AppMenuBar` | 实时性能面板、队列/缓存指标、并发图表渲染 |
| `/admin/users` `/admin/audit` `/admin/shares` | 列表管理 | `DataTable`（固定列/列宽记忆/多选/范围复制）、`Filter`、`Dialog` | 审计海量行虚拟化、批量操作 |
| `/admin/personas` `/admin/settings` `/admin/diagnostics` `/admin/service` `/admin/datastores` `/admin/knowledge` `/admin/market` `/admin/deps` | 系统设置与诊断 | `Setting`、`Form`、`Sheet`、`DescriptionList`、`Tree`、`Diff`、`Tooltip` | 组合声明预览、诊断面板、依赖/服务控制 |
| `/share/:id` `/s/:token` `/schema-mismatch` `/404` | 公共页与异常页 | `Empty`、`Alert`、`Button`、`StatusBar` | 匿名安全渲染、只读视图 |
| 第二个窗口：Quick Ask（Electron quick-ask 移植） | 无边框小窗 | `Input`、`Editor`、`Button`、`Notification` | 全局快捷键唤起、发后即走 |
| 团队 Web（`chiron-web` wasm） | 上述页面的 wasm 子集 | 同一 `chiron-ui` 页面；隐藏本地 OS 能力 | 复用同一套组件与主题；降级矩阵见 §7.6 |

### 7.4 重点页面体验

**Chat（核心）**
- 左侧会话列表（可变行高、分组、搜索、批量归档/删除）；右侧上下文 Inspector（模型、预算、上下文
  压缩条、权限模式、工具启用）。
- 转录区：`MessageScroller` 虚拟化 + 贴底/滚动锁；消息气泡支持 Markdown/HTML 原生富文本、任务列表
  可勾选、代码块使用 `Editor` 只读态（tree-sitter 高亮、可复制、选区、括号配对）；流式输出按帧合并，
  长输出不掉帧（1.2 性能数据支撑）。
- 工具调用卡：`Collapsible`/`Diff`/`DataTable` 渲染参数、结果、命令输出；危险操作 `AlertDialog`
  默认 `Danger` 变体使焦点停在取消；审批请求进入 Notification + 状态栏徽标。
- 运行中追加指令、停止/重试、子 Agent 步骤树、压缩后回读标记、断流恢复提示；所有块具备
  `accessibility_id` 与键盘可达（1.1/1.2）。
- 附件拖拽（`Attachment`）、文件/图片预览、`@` 引用项目文件（Command/List 首字母定位）。

**Workbench（工作面）**
- Dock 布局：文件树（`Tree` 多选）｜编辑器（`Editor`：tree-sitter、LSP 诊断/补全/hover/
  signature help/rename/snippet、正则查找替换、多光标 occurrences、行操作、括号/inlay hint）｜
  右侧 Git/检查器｜底部终端（PTY/自研渲染）与问题面板（diagnostics 汇总）；全部可拖拽、可序列化。
- `Diff`：统一/分栏（`split_ratio`）、`DiffAnnotation::full_width`、`DiffHunkSeparator::None` 紧凑模式、
  `span_highlights` 字符级 diff；暂存/提交/丢弃/分支切换/还原点/影子工作区 apply 与漂移检测。
- Git 提交历史：`DataTable`（固定列、列宽记忆、范围选择复制）。
- 文件预览：Markdown/HTML 原生（`TextView` 1.2 measure 与更完整 HTML）；图片原生；PDF/Office/
  Mermaid/KaTeX/3D 通过 WebView2 popup 或 Rust 方案（§7.6）。
- 项目搜索：Rust `grep-searcher`/`ignore` 后端，结果 `searchable_list` 虚拟化 + 高亮；10MB 文件
  搜索利用 1.2 优化。

**Home 与 Admin Monitor**
- Home：最近会话、快捷新会话/Quick Ask、用量趋势、模型分布、上下文/记忆统计、系统监控（可选
  实时采样图表，类似 gpui-kit `system_monitor` 示例）。
- Admin Monitor：实时吞吐、延迟分布（Scatter/Line）、队列深度（Area）、缓存命中（RadialBar）、
  历史价格/用量（Candlestick 用于价格区间或成本波动）；图表全原生、无 Web 图表库。

**原创与艺术表达**
- 欢迎/空状态：使用 GPUI 原生绘制（渐变、微动效、品牌插画）与 `Empty` 组件；减少动效偏好下自动降级。
- 主题：「Chiron Light/Dark」+ 30+ 内置主题即时切换（`Theme` 全局预览）；图表、编辑器语法高亮、
  终端 ANSI 色随主题联动。
- 工作区布局：用户可保存多个命名布局（Dock 序列化）；`GridLayout` 用于市场/媒体/首页卡片。

### 7.5 `gpui-kit 1.2.0` 特性运用矩阵

| 能力（版本） | Chiron 使用场景 | 页面/模块 |
| --- | --- | --- |
| Dock（含 1.1 底部 dock、tab 变体、溢出菜单、拖拽重排、落点线、可序列化） | 工作台/聊天/设置的分栏与多标签布局持久化 | Workbench、Chat |
| `Editor`（1.2：signature help、rename、snippet、正则搜索替换、多光标、行操作、DocumentHighlight、括号高亮、inlay hints、`replace_ranges` 原子编辑、`Ctrl+Shift+Z`） | 工作台代码编辑、Chat 代码块只读高亮、配置 JSON 编辑 | Workbench、Chat、Settings |
| tree-sitter（0.27）+ syntect（增量 0.85ms） | 代码高亮、符号、LSP 协议对接 | Workbench、Chat 代码块 |
| `Diff`（1.1 span_highlights/partial files、1.2 hunk 分隔/全宽注解、`split_ratio`） | 影子工作区 diff、Git 暂存/提交、知识库变更 | Workbench、Knowledge |
| `DataTable`（虚拟滚动、固定列、多选、1.2 单元格范围复制、`fill_column`、列宽/顺序记忆、行菜单 Shift+F10） | 会话/用户/审计/模型/价格/知识文档/提交历史 | 所有列表页、Admin |
| `virtual_list`/`List`/`Tree`/`searchable_list`（1.1 多选、1.2 可变行高、Home/End） | 文件树、会话列表、技能树、搜索结果 | Sidebar、Workbench、各列表 |
| `Chart`（含 1.2 RadialBarChart/ScatterChart/CandlestickChart 及 y 轴域/刻度/格式） | 用量、监控、成本、健康度可视化 | Home、Billing、Admin Monitor |
| `TextView`/Markdown/HTML（1.1 on_link_hover、选区重着色、块样式；1.2 measure、HTML 扩展、嵌套安全 >32 层降级纯文本） | Chat 转录、技能/知识/文档渲染、隐私文本 | Chat、Knowledge、Skills |
| `MessageScroller`（`scroll_to_offset`） | 长转录虚拟滚动与贴底策略 | Chat |
| `Bubble`、`Tag`、`Badge`、`Avatar`、`Kbd`、`Skeleton`、`Shimmer`、`Spinner`、`Progress`、`Empty` | 消息外观、状态、加载、空态 | 全局 |
| `Form`（1.0 字段错误态）、`Input`/`Textarea`、`NumberInput`（PageUp/Down）、`OtpInput`、`Combobox`/`Select`（可变行高、首字母高亮、禁用项跳过）、`Checkbox`（indeterminate）、`Radio`、`Switch`（rem 缩放）、`Slider`、`ColorPicker`、`DatePicker`/`TimeField`（jiff、`date_formatter`）、`Calendar` | 设置、登录、2FA、模型配置、筛选器 | Auth、Settings、Admin |
| `Command`（匹配高亮、首字母定位） | 全局命令面板 Ctrl+K | 全局 |
| `AppMenuBar`/菜单/native menu（1.2 Alt/F10、首字母、Home/End、`set_window_menu`） | 菜单栏与上下文菜单、行菜单、复制粘贴快捷键 | 全局、Workbench、DataTable |
| `Dialog`/`AlertDialog`（`Danger`、`DialogId`、`active_dialog`）、`Sheet`、`Popover`、`HoverCard`、`Tooltip`、`Notification`（timeout/closable）、`ContextMenu` | 审批、确认、详情面板、通知中心 | 全局 |
| `Setting`（搜索清除）、`DescriptionList`、`Accordion`、`Collapsible`、`Sidebar`、`Toolbar`、`StatusBar`、`TitleBar`、`WindowBorder` | 应用壳、设置页、状态栏 | 全局 |
| `GridLayout`（拖拽/缩放）、`Carousel`、`Pagination`、`Stepper`（问卷）、`Questionnaire`、`Rating`、`History`、`Clipboard`、`Attachment`、`LiveRegion`、`Marker`、`Legend` | 市场/媒体卡片、向导、评分、复制、附件、无障碍播报 | Market、Media、Welcome、Chat |
| 50+ 主题（浅/深）、`Theme`、`Colorize`、`Theme` token、`reduce_motion`、全局 RTL、13 种组件内置文案 | 品牌主题、即时切换、无障碍、i18n/RTL | 全局 |
| AccessKit 无障碍（`accessibility_id`、角色/名称/状态/关系、Inspector 无障碍树与焦点顺序） | 全键盘操作、屏幕阅读器、自动化测试 | 全局 |
| `gpui-kit` driver / `#[gpui_kit::test]` / test-support | UI 集成测试（真实组件、无头窗口、指针/键盘模拟、状态/焦点/布局/无障碍断言） | CI/测试 |
| `inspector`/`profiler`（dev） | 开发调试、帧耗时定位 | 开发 |
| wasm 构建（关闭 `web-threads`） | 团队 Web 客户端 | `chiron-web` |
| `gpui-webview`（wry 0.57，独立窗口/Popup） | PDF/Office/Mermaid/KaTeX/3D 等富媒体独立预览窗 | Media、Chat、Knowledge |
| 1.0/1.1 其他：`speech`（可选）、`InlayHint`、`SelectableText` 范围 reveal、左侧滚动条、`DockSkin`、`WindowBorder` 圆角、`MessageScroller` | 细节体验 | 选配 |

### 7.6 富媒体与能力缺口策略

| 类型 | 方案 | 限制/备注 |
| --- | --- | --- |
| Markdown、HTML、代码、表格、普通图表 | gpui-kit 原生 | 优先全原生 |
| Mermaid 图 | 方案 A：`gpui-webview` 独立 Popup 渲染（本地打包 mermaid.js）；方案 B：Rust 侧解析为有限图形（M4 评估） | Windows 上 WebView2 覆盖边界内内容，只能独立窗口/Popup，不能内嵌在 dock 面板中 |
| KaTeX 数学公式 | M4 评估 Rust 数学排版（`ttf-parser`/自研）或 WebView2 Popup；先用源码/纯文本降级 | 同上 |
| PDF | 原生 `pdf-extract` 文本 + 页面图片（`pdfium-render`/`mupdf` 评估）或 WebView2 Popup | 优先 Popup 保真 |
| Office/文件预览 | WebView2 Popup（与旧 file-viewer 能力对齐） | 独立窗口 |
| 3D/WebGL/地图/复杂可视化 | WebView2 Popup；不在主界面内嵌 | 独立窗口 |
| 视频/音频 | `gpui-kit speech` 仅 TTS；播放器自研或 Popup | 中间件评估 |
| 终端 | 自研 `chiron-term`：`alacritty_terminal`/`wezterm-term` 模型 + GPUI 绘制 + `portable-pty` | 最大自研项，M3 预留缓冲 |
| 会话地图/节点图 | 自研 Canvas 节点图（GPUI 元素） | 替代 Vue Flow |
| 画板/画布类 | `canvas` 元素 + 自研交互 | 按需 |

### 7.7 交互、快捷键与命令面板

| 快捷键 | 动作 |
| --- | --- |
| `Ctrl+K` / `Ctrl+Shift+P` | 命令面板（全局） |
| `Ctrl+N` / `Ctrl+Shift+N` | 新会话 / 新窗口（quick ask） |
| `Ctrl+P` | 快速打开文件（工作台） |
| `Ctrl+Shift+F` | 项目搜索 |
| `Ctrl+B` / `Ctrl+J` | 切换侧栏 / 底部面板 |
| `Ctrl+\`` | 终端 |
| `Ctrl+Shift+E` | 工作台/资源管理器 |
| `Alt`/`F10` | 进入 AppMenuBar（1.2 内置） |
| `Ctrl+Shift+Z` | 重做（1.2 Windows 修复） |
| `Esc` | 关闭浮层/取消编辑 |
| `Ctrl+,` | 设置 |

- 所有菜单/上下文菜单项带 `accessibility_label`；按钮/输入/树/表均给 `accessibility_id`；焦点环统一。
- `Drag & Drop`：文件到 Chat 附件/工作区；TabBar 拖拽重排（1.1 `on_reorder`）、拖入 Dock。
- 状态保存：窗口位置/尺寸/最大化、Dock 布局、标签、分栏比例、主题/语言/字号、滚动位置（按会话）。

### 7.8 主题、排版、动效、无障碍与 i18n/RTL

> **2026-12-30 用户追加 DSH 全量视觉重构**：`Chiron Light` / `Chiron Dark` 的视觉 token 已改为由
> DSH 语义主题派生；本节旧的 zcode-skin 调校、Geist 字体与视觉/布局数值若与本次命令冲突，以
> `docs/dsh-visual-redesign.md` 的 DSH 参照与实现为准；功能、安全与数据契约仍按本 PRD。后续阶段
> 仍在进行，不代表全量重构完成。

- 主题：`Chiron Light`、`Chiron Dark` 作为默认品牌主题（从旧 `zcode-skin.css` tokens 映射并重新调校），
  系统跟随；可在设置中切换 gpui-kit 30+ 主题；每个主题包含编辑器语法高亮与终端 ANSI 色板。
- 排版：字号阶梯与行高作为 token 守卫（旧 `check-font-size-ratchet` 的等价）；等宽与比例字体回退链。
- 动效：统一时长/缓动 token（旧 `check-motion-tokens` 等价）；`reduce_motion` 全局遵循。
- 无障碍：AccessKit；全键盘可达；`LiveRegion` 播报流式回合/通知；对比度 token 校验；`Inspector` 用于
  开发期审核无障碍树与焦点顺序。
- i18n：保留 `zh-CN`、`en-US`、`ar` 三语言（沿用旧 locale 文件作为迁移源，改由 Rust 资源/编译期表生成）；
  `ar` 启用 RTL 全局布局；gpui-kit 内置 13 种组件文案可独立于应用文案使用；文案 key 守卫（未使用/
  缺失 key 检查）改写成 `chiron-ui` 单测。
- 高 DPI/多显示器：M1 验收 100%/125%/150% 缩放与多屏窗口状态恢复。

### 7.9 设计系统质量守卫（旧前端脚本 Rust 化）

保留等价检查为 `chiron-ui` 的单元测试 / `chiron-lint`（cargo test 或 xtask）：

| 旧脚本 | Rust 等价 |
| --- | --- |
| `check-z-index-tokens.mjs` | `chiron-ui` token 单测：层级枚举唯一且有序 |
| `check-theme-token-contract/parity.mjs` | 主题 token 结构与所有主题一致性的测试（编译期/单测） |
| `check-motion-tokens.mjs` | 动效 token 测试；`reduce_motion` 行为测试 |
| `check-font-size-ratchet.mjs` | 字号阶梯常量与使用检查 |
| `check-i18n*.mjs` | 翻译表编译期存在 + 未用 key 测试 |
| `check-a11y.mjs` | UI 集成测试断言 `accessibility_id`/角色/焦点顺序 |
| `check-transcript-scroll.mjs` | `MessageScroller` 贴底/用户上滚锁定的单测与 UI 测试 |
| `check-rtl-logical.mjs` | RTL 布局方向测试（含 `ar` 快照） |

---

## 8. Workspace 与模块规划

```
rust/crates/
  chiron-contract     契约类型/SSE 事件/校验/生成（contracts/*.json 事实源；DTO 共享）
  chiron-core         领域模型：Tenant/User/Session/Message/Turn/Project/Knowledge/Memory…、错误码、配置
  chiron-store        仓储 trait + sqlite（桌面）/ postgres（团队）+ migrations + 文件/对象存储
  chiron-gateway      axum 路由/auth/RBAC/SSE/限流/审计/管理 API（库 + 可执行）
  chiron-engine       Agent 循环、Provider 客户端、工具、子 Agent、压缩、预算/门禁、影子、知识、记忆、插件/MCP、沙箱策略、文档管线（Rust 部分）
  chiron-platform     Windows/OS 能力：单实例、托盘、快捷键、通知、DPAPI/密钥、Windows Hello、TOTP、更新、路径/URL 守卫、进程、WebView 弹窗、设备桥
  chiron-client       UI 与服务间调用接口（进程内实现 + HTTP/SSE 实现，供桌面/Web 共用）
  chiron-ui           设计系统 + 应用壳 + 全部页面组件（编译到桌面与 wasm）
  chiron-desktop      桌面入口：gpui-kit 窗口 + tokio runtime + 内嵌 gateway/engine/store + 生命周期
  chiron-cli          运维 CLI：start/stop/status/health/migrate/import-legacy
  chiron-acp          ACP 适配
  chiron-web          wasm 入口 + 静态资源构建
  chiron-bench        基准与性能采集辅助
  chiron-term（可选独立）终端模型与渲染
```

| crate | 主要职责 | 关键测试 | 依赖要点 |
| --- | --- | --- | --- |
| `chiron-contract` | 内嵌/校验 5 份契约；DTO 与 SSE 7 族；`contracts` 可生成 OpenAPI/TS 类型（Web 过渡期） | 契约测试、版本测试 | serde/serde_json；不依赖网络 |
| `chiron-core` | 纯领域逻辑，无 IO | 单测/proptest | 无外部服务 |
| `chiron-store` | 仓储 trait、迁移、事务、导入旧数据 | 临时库集成测试（sqlite/postgres feature） | sqlx/rusqlite |
| `chiron-gateway` | 认证/路由/SSE/RBAC/审计/限流 | 单测 + 路由契约测试 + tower oneshot 集成 | axum/tower-http |
| `chiron-engine` | 回合执行、事件、工具、审批、重连、Provider 适配 | 单测/契约/端到端 mock LLM | reqwest/tokio |
| `chiron-platform` | OS 能力与安全存储 | 平台 mock 单测；真机 smoke | windows 等 |
| `chiron-ui` | 布局/页面/组件/主题/i18n/设计守卫 | gpui-kit UI 集成测试 + 快照 | gpui-kit 1.2.0 |
| `chiron-desktop` | 组合根、窗口、生命周期、自动更新 | 启动 smoke + 安装包验证 | gpui-kit、全部内部 crate |
| `chiron-web` | wasm 入口、路由（团队 Web 子集） | wasm check + 浏览器 smoke | gpui-kit wasm |

依赖方向：`chiron-core`/`chiron-contract` 为底层；`store`/`gateway`/`engine`/`platform` 依赖它们；
`client` 依赖 contract/core；`ui` 依赖 client/contract（不直接依赖 store/engine）；`desktop` 与 `web`
依赖 ui 与各自后端。

---

## 9. 数据模型与迁移

- **Schema 来源**：以旧 PostgreSQL schema（27 个 Alembic 版本）为语义基线，重写为 Rust `migrate!` 脚本；
  桌面 SQLite 版本与团队 PostgreSQL 版本保持同构的领域模型（字段/枚举一致，SQL 方言差异隔离）。
- **领域对象**：租户/用户/角色/权限、会话/消息/回合、项目/影子工作区/manifest、知识库/文档/块/索引、
  记忆/摘要/冲突、技能/Agent Profile/插件/MCP/市场条目、审计日志/用量/价格、设置/KMS 密钥引用、
  分享/通知/媒体对象、设备/票据。
- **旧数据迁移**（`chiron-cli import-legacy`）：
  1. 读取旧 PG（或旧 `config.json`/DPAPI token/本地文件目录）；
  2. 干跑生成映射与校验报告（条数/校验和/密钥引用）；
  3. 导入 SQLite/新 PG，幂等、可断点续跑；
  4. 失败可回滚（不破坏旧库；旧栈只读保留一个版本周期）。
- **迁移测试**：每个 migration 的 up/down（若支持）/幂等；迁移前后 compare 脚本；M2/M5 各一次真实数据干跑。
- **兼容**：`config.json` 路径与键兼容读取；DPAPI 令牌（Windows）由 `chiron-platform` 解密并迁移到新存储；
  bcrypt 旧哈希登录兼容，成功登录后按策略升级到 Argon2；SSE `version=2` 与 7 族事件保持。

---

## 10. 安全与合规

| 域 | 要求 |
| --- | --- |
| 入口唯一 | 团队模式所有业务请求经网关；桌面 UI 默认不暴露网络端口（进程内调用），回环兼容端口仅绑定 `127.0.0.1` 且带随机令牌；引擎不接受外部直连 |
| 认证/授权 | JWT/session cookie、RBAC 与平台管理员角色映射、邀请/改密、2FA/TOTP、Windows Hello；密码哈希兼容与升级 |
| 凭据 | Provider 密钥信封加密（KMS 可插拔）、DPAPI 本地存储、secret 脱敏/阻断、`no_retention` 模式 |
| 隔离 | `credentials=isolated` 禁用浏览器/代理工具；`network=offline` 拦截外呼；命令/Git 走沙箱或本机隔离；影子工作区默认写影子、apply 前漂移检测与还原点 |
| 路径/SSRF | 文件工具 `safe_join`；出站受控客户端；批准根路径；打开路径守卫 |
| 审计 | 敏感操作（审批/密钥/登录/租户/设置变更）写审计，不记 prompt 明文 |
| 供应链 | `cargo-deny`（许可证/漏洞/重复）、`cargo-audit`、锁文件；更新包签名与验签（复用现有签名链）；`THIRD_PARTY_NOTICES.md` 更新 gpui-kit/Lucide/Geist |
| 输出栅栏 | 转录/预览中和 secret、HTML/Markdown 安全渲染（1.2 深层嵌套安全降级）；WebView2 弹窗隔离、CSP/导航白名单 |
| 第三方许可 | gpui-kit Apache-2.0（文档 CC BY 4.0）、GPUI/Zed 许可、Lucide/Geist 等登记 |

---

## 11. 旧栈分批移除与注释/文档清理

### 11.1 原则与门槛

1. **替代在先，删除在后**：每批删除前，对应能力已由 Rust 实现并通过 parity 验收（旧功能对照表 +
   UI 集成测试 + 端到端 smoke）。
2. **按里程碑切流**：旧 Go/Python 继续服务旧客户端直到 Rust 网关/引擎在灰度顺序中接管
   `/v1/auth` → `/v1/sessions` → `/v1/agent` + `/v1/events` → `/v1/admin`；每步有反代回滚。
3. **删除独立成批提交**：每批为独立 PR/commit，删除后 CI 全绿、`git grep` 无悬挂引用、契约不变或已更新。
4. **不毁数据**：涉及用户数据的切换（本地库/迁移格式）要求 canary 稳定 + 回滚演练后再删旧实现。
5. **保留历史**：git 历史与备份 tag（如 `pre-gpui-kit-cleanup`）不动；文档不保留旧设计稿，只留 PRD/ADR/
   迁移记录。
6. **桌面先、团队后**：Electron 壳随 Rust 桌面替代立即删；Vue SPA 仍承载团队 Web，直到 `chiron-web` +
   Rust 网关接替团队模式后整体删除（所以旧 Vue 与 Go 网关的删除晚于桌面壳）。

### 11.2 依赖链（避免误删）

```
Rust 桌面替代 Electron  ──► 删 frontend-vue/electron + electron-builder + 桌面打包脚本
                                   │
Rust Web/网关替代团队模式 ─► 删 frontend-vue/src（Vue）+ Go 网关 + Python 引擎（按模块）
                                   │
PageIndex/文档管线 Rust 化 ─► 删 pageindex-service + Python sidecar 残留
```

说明：旧 Vue SPA 由 Go 网关托管给浏览器，删除 Electron 不影响团队模式；去除 `frontend-vue` 整个目录
必须等团队 Web 切换到 `chiron-web` 之后。

### 11.3 分批删除清单

| 批次 | 建议时机 | 删除内容 | 前置条件 | 保留替代 |
| --- | --- | --- | --- | --- |
| **B0 骨架与卫生** | M1（随 PRD 批准） | `rust/crates/chiron-desktop` 占位 hello 常量/日志；过时的 `GPUI_KIT` 1.0 版本串；`appendix` 中标记的无效注释；`docs/overhand.md` 中已完成事项；`reports/comment-audit-summary.json`（可重新生成）；已删文档的残留引用（CI/脚本/注释） | 本 PRD 批准 | 更新 `docs/overhand.md` 指向本 PRD |
| **B1 旧栈注释与死代码卫生** | M1–M2（可并行，分批提交，不动功能代码） | 旧 Electron/Vue/Go/Python 中经 `scripts/comment_cleanup.py` 判定可删的冗余整行注释、被注释掉的代码、过时注释（保留工具指令、许可证头、docstring 与安全/并发约束说明）；明确无引用的死文件/死导出；已删文档的残留引用（CI/脚本/注释）；经引用审计确认未使用的 Electron 模块 | 每批有等价 `--check` 检查 + 该语言构建/测试通过 + `git grep` 无悬挂引用；旧栈功能仍在线 | 旧栈测试暂留（B2–B6 随功能删除） |
| **B2 Electron 壳（整体移除）** | M2 末（Rust 桌面灰度稳定 + 回滚演练后） | 整个 `frontend-vue/electron/`（含 `main.cjs`、`preload.cjs`、`supervisor.cjs`、`quick-ask.*`、各平台模块、`__tests__`）、`frontend-vue/electron-builder.yml`、桌面打包 npm 脚本、相关 CI 步骤/模板/签名脚本引用、`sandbox-service`（若已由 Rust 隔离替代）、`desktop-local/`（由 `chiron-store`/安装器替代） | Rust 桌面可安装/自动更新/数据迁移真机通过；团队模式不依赖 Electron；Rust 平台能力 parity（单实例/托盘/快捷键/通知/Quick Ask/DPAPI/2FA/更新/本地栈管理） | `rust/crates/chiron-desktop`、`chiron-platform`、安装器 |
| **B3 Vue 页面（按页）** | M6–M7（团队 Web 灰度切到 `chiron-web` 后逐页确认旧路由无流量） | 对应 `frontend-vue/src/views/*.vue`、`components/**`、`composables/**`、`stores/**`、`router` 条目、`api/**` 类型、`locales` 旧文案（迁移到 Rust 资源后删）、`workers/**`、`styles/zcode-skin.css`（token 迁完后）、前端质量脚本（迁移为 Rust 测试后）、`public/` 旧静态资源 | 对应页面在 `chiron-web` 有 UI 集成测试与 parity 验收；旧路由访问日志确认无流量；旧 Vue 仍由旧构建产物服务，不在桌面壳删除时提前删源码 | `chiron-ui` 对应模块、`chiron-web` |
| **B4 Vue 整体与构建** | M6/M7 | 整个 `frontend-vue/`（src、public、scripts、index.html、vite/vitest/tsconfig/eslint、Dockerfile、nginx.conf、security-headers.conf、pnpm 锁、dist/release、node_modules） | `chiron-web` wasm 团队 Web 稳定 + 灰度 2 个版本 | `chiron-web`、`rust/`、新静态托管 |
| **B5 Go 网关** | M5–M7（按路由切流） | `cmd/chiron`、`cmd/chiron-cli`、`cmd/chiron-acp`、`internal/**` 各包（api/auth/session/engine/db/storage/settings/market/im/agentgoal/kms/…）、`go.mod`/`go.sum`、Go 测试与 `make` 目标 | Rust 网关/引擎/客户端接管全部灰度路由并有回滚演练；`chiron-cli`/`chiron-acp` 已有 Rust 对应 | `chiron-gateway`、`chiron-engine`、`chiron-cli`、`chiron-acp` |
| **B6 Python 引擎与数据栈** | M4–M7（按模块） | `python-engine/app` 各模块（agent/tools/knowledge/memory/plugins/shadow/isolation/im/providers/queue/…）与 `python-engine/tests`、requirements/lock、venv 准备脚本；`migrations/`（Alembic，改为 `chiron-store` migrations 后）；Python 构建/安装脚本；`pageindex-service`（Rust 文档管线替代后）；`bundled` 中仅 Python/Node 使用的包；`vendor/` 旧运行时；`.go-version`；旧 Docker/docker-compose 配置改 Rust 版 | 对应模块 Rust 实现 parity；知识/PageIndex 迁移完成；团队 PG 数据迁移演练 | `chiron-engine`、`chiron-store`、Rust 文档管线（`ort`/`fastembed` 等） |
| **B7 文档/脚本/清理收尾** | M7（与各批并行） | 过时 README/运维文档以外的旧文档（延续已删政策，仅保留 PRD/ADR/迁移记录/合规 Markdown）；旧发布脚本、`Makefile` 旧目标、旧 CI workflow（Go/Python/Vue/Electron 打包、docs 已删）；冗余整行注释（按 `scripts/comment_cleanup.py` 清单，旧代码随删，Rust 公共项保留 doc）；死代码（`cargo machete`/`cargo udeps` 检查） | 每个删减点有引用检查与 CI 验证 | 精简后的 `scripts/`（见 §11.4） |

### 11.4 最终仓库形态（保留清单）

- `rust/`（全部 crates）、`contracts/`、`assets/`、`licenses/`、`deploy/`（新安装器/签名/发布配置）、
  `.github/workflows/`（rust CI、release、签名校验）、`docs/`（本 PRD、ADR/迁移记录、合规文档）、
  `SECURITY.md`、`THIRD_PARTY_NOTICES.md`、`LICENSE`、`.gitignore`/`.gitleaks.toml`。
- **允许保留的少量脚本**：Windows 代码签名与发布/校验脚本（`scripts/sign-windows.ps1` 等，最终可改写为
  Rust xtask）、安装包验证、契约提取/检查（`scripts/extract_contracts.py`，M5 前保留，M7 可迁移到
  `chiron-contract` 子命令）、性能采集脚本（`scripts/perf/`）。除此之外不再保留 Go/Python/Node 业务代码。
- 目标：最终仓库业务代码 ≈ 10–14 万行 Rust（视功能范围），删除旧代码约 34.6 万行，依赖与 CI 品类收敛到
  单一工具链（Rust + 少量 PowerShell/Python 脚本 + Git）。

### 11.5 注释与文档清理规范

- **清理对象**：复述代码的注释、被注释掉的代码、过时/误导注释、已删文档的引用、TODO 无主项（转为
  issue 或删除）、重复的 changelog 式注释。
- **保留对象**：`///`/`//!` 公共 API 文档（Rust 要求 `missing_docs` 检查）、unsafe 安全理由、非显然的
  「为什么」注释、事务/锁/安全/性能约束说明、许可证头、工具指令（`//go:build`、`# type: ignore` 等旧栈
  中的指令保留到对应文件被删）。
- **做法**：旧栈冗余注释集中在 B0/B1 用 `scripts/comment_cleanup.py` 给出的整行清单清理，并随 B2–B6 的功能删除一并去掉（不再对已删代码二次扫描）；Rust 新代码以
  `cargo clippy --workspace --all-targets -- -D warnings`、`cargo doc --no-deps` 零警告、公共项文档、
  `scripts/comment_cleanup.py` 的规则迁移为 Rust lint/评审检查。
- **文档**：删除旧规划/设计稿（已执行）；只保留本 PRD、`docs/overhand.md`（收尾后转为历史/移除）、
  ADR（必要时少量 `docs/adr-*.md`）与迁移说明；每个里程碑更新 PRD 的完成状态，不新增重复文档。

---

## 12. 里程碑与验收（团队假设 2–3 名 Rust 工程师）

> 工时为目标估算，按垂直切片推进；每个里程碑出口需：功能 parity 表通过、性能门槛达标、测试/CI 绿、
> 本批删除完成。

| 里程碑 | 估算 | 交付 | 出口验收 | 删除批次 |
| --- | --- | --- | --- | --- |
| **M0（已完成）** | — | spike 报告、5 crate 骨架、契约校验、注释审计与报告、CI 骨架 | 已记录（`reports/m0-spike-report.md`） | — |
| **M1 基线与地基** | 2–3 周 | 升级 `gpui-kit =1.2.0`（features 见 §6.1）；两后端（gpui-pre/gpui-fast）spike 与 A/B 基准；**旧版性能基线脚本与报告**；`chiron-ui` 设计系统 + AppShell（TitleBar/Sidebar/StatusBar/CommandPalette/Dock）；`chiron-platform` Windows 基础能力；`chiron-desktop` 单进程服务骨架（tokio + health + 配置/日志/单实例）；IME/RTL/高 DPI 真机验收；i18n 资源迁移管道 | 基线报告审核；设计系统 UI 集成测试与快照；平台能力单测 + 真机 smoke；冷启动目标 ≤1.5s 的骨架验证 | **B0** |
| **M2 核心对话闭环** | 4–6 周 | `chiron-store`（桌面 SQLite + migrations + 导入旧数据干跑）；`chiron-engine` provider/流式/工具循环/审批/压缩/预算/取消/恢复；`chiron-gateway` auth/session/agent/events + RBAC + 兼容 SSE；`chiron-client`；Chat 页面（会话列表/转录/流式 Markdown/工具卡/审批/附件/模型切换）；`chiron-cli import-legacy` | Chat parity 清单全过；流式/长转录/页面切换性能达标；端到端 smoke（本地 owner 登录→回合→审批→落库→断流恢复）；安全测试（secret、路径、SSRF） | **B1**；Rust 桌面灰度稳定后 **B2** |
| **M3 工作台** | 4–6 周 | Dock 工作台；文件树/Editor（tree-sitter+LSP）/Diff/Git/搜索/文件预览；`chiron-term` 终端；影子工作区、检查点/还原；SessionMap；富媒体策略（WebView2 popup） | Workbench parity；大文件/大表格/搜索性能达标；LSP 集成测试；真机键盘/IME | 无新批（B2 余项收尾；B5/B6 按模块 parity 后启动） |
| **M4 知识与扩展** | 4–6 周 | Knowledge/PageIndex 客户端与 Rust 文档管线起步；Memory；Skills；Agents；Plugins/MCP；Market；Media；Notifications；Billing/Prices；Models/Providers；Profile/API Keys；Welcome/Onboarding；Admin 全套页面（Monitor/Providers/Users/Audit/Personas/Settings/Shares/DataStores/Diagnostics/Service/KnowledgeConfig/MarketSources/Deps） | 各页面 parity；Admin 权限与审计测试；图表/大表性能达标；知识库/记忆数据迁移干跑 | **B5/B6** 模块级删减（Rust 模块灰度切流后）；Vue 页面删除留待 M6（B3） |
| **M5 团队服务与安全** | 3–4 周 | 团队 `chiron-server`（Postgres + 可选 Redis）部署；TLS/反代；多租户/RBAC/邀请/2FA/审计；配额/计费；IM 机器人；KMS/信封加密/轮换；`chiron-acp`；设备桥/浏览器自动化；安装器、签名、自动更新链 | 团队模式端到端与负载测试；安全清单；安装/更新真机；灰度切流演练（`/v1/auth`→…） | **B5**（按路由灰度）；**B6**（按模块） |
| **M6 Web wasm 与跨平台** | 3–4 周 | `chiron-web` 接 gpui-kit wasm 并打包、网关托管；团队 Web 页面全量切换；macOS/Linux 构建与基础能力；CI 矩阵 | 浏览器 smoke（Chrome/Edge/Firefox）；wasm 体积与性能；跨平台构建 | **B3/B4**（团队 Web 稳定 + 灰度 2 版本后）；**B6** 收尾 |
| **M7 旧栈退役与发布** | 2 周 | 删除剩余旧栈；注释/死代码/文档清理；契约定稿；性能报告「旧版 vs Rust 版」；发布 v2.0（D-3） | 全部删除批次完成；CI 绿；无残留引用；发布检查清单；回滚演练记录 | **B5/B6** 收尾、**B7** 及全部剩余 |

总计约 22–30 周（6–7 个月）到 M7；若首发范围收窄（D-4），M4/M5 可并行部分后置。

---

## 13. 测试、CI 与发布

- **单元/契约**：`cargo test`（或 `cargo-nextest`）全 workspace；`chiron-contract` 契约测试；SSE 事件族与
  终态/错误/审批测试；网关路由 oneshot 集成测试；存储迁移测试；`insta` 快照；`proptest`（事件/解析边界）。
- **UI 集成测试**：gpui-kit `#[gpui_kit::test]` + driver：真实组件渲染、指针/键盘模拟、状态/焦点/布局/
  无障碍断言；关键页面（Chat/Workbench/CommandPalette/审批）覆盖；无头模式进 CI。
- **端到端**：本地 mock LLM（沿用或重写为 Rust 测试服务）跑完整回合/工具/审批/影子工作区；安装包后
  `verify-after-build` 的 Rust/PS 版（端口/健康/登录/启动/卸载/升级）；数据导入干跑。
- **性能**：`criterion`（夜间/发布前全量 + PR 子集）、`chiron-bench`、`scripts/perf/` 端到端；阈值回归门禁。
- **CI 矩阵**：`rust.yml`（fmt/clippy/test/wasm check + nextest + 基准 smoke）；新增 Windows 安装/签名/
  更新验证 job；迁移期间旧 Go/Python/Vue CI 保留至对应栈删除；`cargo-deny`/`cargo-audit`；缓存
  Cargo registry/target + sccache。
- **发布**：Windows 安装器（NSIS 或自研，appId/更新通道按 D-3）、代码签名与验签、差异更新、
  发布说明与迁移指引；版本号策略见 D-3。

---

## 14. 风险与缓解

| 风险 | 影响 | 缓解 |
| --- | --- | --- |
| 10× 指标口径与旧版基线偏差 | 目标可信度 | M1 首周冻结基线；按「≥10× 相对改善」重算绝对阈值；报告中透明呈现口径 |
| gpui-kit 1.2.0 / GPUI Fast 稳定性与 API 行为变化 | 返工 | pin `=1.2.0`；两后端 A/B，保留 `gpui-pre` 回退；升级独立 PR；关键页面 UI 测试覆盖；跟踪 release notes 行为变更（AlertDialog 默认焦点、ToggleGroup tab stop、Ctrl+C 复制单元格等） |
| 富媒体缺口（Mermaid/KaTeX/Office/PDF/3D）与 WebView2 覆盖限制 | 功能降级 | 原生优先；缺口统一独立 WebView2 popup；路线图内评估 Rust 渲染；明确降级矩阵 |
| 终端/节点图自研风险 | 工期 | M3 预留缓冲；优先满足核心终端（PTY、256 色、复制粘贴、查找）；节点图降级列表/简化视图 |
| 重写范围大（≈34.6 万行旧代码，2–3 人） | 延期 | 垂直切片、桌面主路径优先；非核心（IM/市场/高级管理）后置；D-4 范围收窄机制 |
| 数据迁移/兼容失败 | 用户数据风险 | 干跑、校验、回滚；旧库只读保留一个周期；bcrypt/DPAPI/config 兼容测试；canary 2 版本 |
| Windows 真机能力（IME 中文、RTL、托盘/快捷键/通知/多屏/高 DPI、Windows Hello） | 体验 | M1 真机验收；gpui-kit 1.1/1.2 IME/RTL 修复验证；失败则记录并平滑降级（如输入法候选窗） |
| 进程内直连绕过鉴权 | 安全 | 桌面接口用 capability 句柄/权限封装，不暴露网络；兼容端口回环 + 随机令牌；安全测试 |
| wasm 能力限制（无 web-threads、WebView 不可用、体积） | 团队 Web | 复用 `chiron-ui` 子集 + 降级矩阵；M6 spike 验证打包与浏览器 smoke；必要时团队 Web 暂留旧版至稳定 |
| 构建/CI 成本（冷 check 2m48s、多 target） | 开发效率 | sccache、nextest、target 缓存、profile 调优；CI 分层（PR 快检/夜间全量） |
| 发布链（签名/更新/安装）迁移中断 | 发版 | M2 起 Rust 安装器与现有签名/更新通道并行验证；旧链路保留到最后切换 |
| 许可证/合规（gpui-kit Apache-2.0、图标、字体、WebView 组件） | 合规 | `cargo-deny`/`cargo-audit`；更新 `THIRD_PARTY_NOTICES.md`、`licenses/`；WebView2 分发条款确认 |

---

## 15. 待确认决策（需评审/拍板）

| 编号 | 决策 | 推荐 | 备选与影响 |
| --- | --- | --- | --- |
| **D-1** | 桌面本地存储 | **SQLite 内嵌**（单进程、启动/内存/包体达标；团队用 PostgreSQL） | 内嵌 PostgreSQL + Redis（兼容旧行为，但多进程/慢启动/大包体，目标指标难达成）；需 `chiron-store` 双后端与导入工具 |
| **D-2** | 渲染后端 | 先官方 GPUI 0.3.0（`gpui-pre`），M1 做 `gpui-fast`（0.1.25）A/B，若 ≥10% 改善且稳定则切 `gpui-fast` | 直接 `gpui-fast`（更激进，风险高）；两后端同 API，切换仅为 feature |
| **D-3** | 发布版本与身份 | 新主版本 **v2.0**（新 appId/更新通道，数据迁移导入旧库） | 续用 `1.261229.x` 号段（更新链融合复杂，旧版本升级语义模糊） |
| **D-4** | 首发功能范围 | 桌面：Chat + Workbench + 知识/记忆/技能/插件/Market + 模型/设置 + 基础管理；IM 机器人/高级管理后台/跨平台放 M5–M6 | 一次性全量 parity（工期显著增加，风险集中） |
| **D-5** | 团队 Web 过渡策略 | `chiron-web` wasm + Rust 网关接管团队模式后整体删旧 Vue；此前旧 Vue 由旧网关继续服务 | 保留旧 Vue 为长期官方 Web（违背全栈 Rust 目标，长期双维护） |

> M1 已启动：D-1 的 SQLite 路径已进入实现，D-2 尚未完成 A/B；D-3 影响发布与更新链，D-4/D-5 影响排期，
> 需在对应里程碑出口前拍板。

---

## 附录 A：参考资料

- GPUI Kit 仓库与文档：https://github.com/longbridge/gpui-kit 、https://gpui-kit.com 、https://docs.rs/gpui-kit
- `gpui-kit 1.2.0` / `1.1.0` release notes（2026-12-28 / 2026-12-21）与 crates.io 版本信息
- 本地：`reports/m0-spike-report.md`、`docs/overhand.md`、`contracts/`、`rust/`
- 旧架构与计划（main 分支历史）：`docs/architecture.md`、`docs/plan.md`

## 附录 B：性能测量口径（M1 落地为脚本）

| 指标 | 旧版测量 | 新版测量 |
| --- | --- | --- |
| 冷启动 | Electron 日志打点/外部计时从进程创建到主窗口 `did-finish-load` + 可交互 | `chiron-desktop` `tracing` 打点（进程入口 → 主窗口首帧可交互），外部 PowerShell 计时 |
| 热启动 | 第二次启动到窗口可交互 | 同左（新进程启动到首帧） |
| RSS/进程数 | 任务管理器/`Get-Counter` 统计整个进程树（Electron + Go + Python + PG + Redis + PageIndex） | `Get-Counter` 统计 `chiron-desktop` 单进程（及子进程） |
| 安装包/安装/升级 | 安装器文件大小；PowerShell 计时 | 同左 |
| 页面切换/滚动/流式帧 | Chrome DevTools Performance / rAF 统计，P99 帧耗时 | gpui-kit 帧计时/`profiler` 或 `tracing` 打点，P99 帧耗时与掉帧数 |
| 大文件编辑/搜索/表格 | 旧前端实际编辑器/表格操作计时 | `chiron-bench` + UI 测试驱动操作计时 |
| 网关吞吐/延迟/扇出/连接 | 同机回环负载工具（`oha`/`wrk` 或 Rust loadgen）对 Go 网关 | 同一工具对 Rust 网关（桌面回环/团队模式） |
| 工具调度/流首字节开销 | 旧 Go→Python HTTP+JSON 往返与 SSE 转发打点 | 进程内 channel 打点（mock LLM 零延迟） |
| 存储 P99 | 旧网关/Python 落库日志/DB 统计 | `chiron-store` 基准（SQLite WAL）与 tracing 打点 |

## 附录 C：旧页面/路由清单（parity 对照基线）

- 页面：`/`（Home）、`/chat`、`/welcome`、`/login`、`/invite/:token`、`/change-password`、`/models`、
  `/agents`、`/skills`、`/billing`、`/billing/prices`、`/profile`、`/api-keys`、`/media`、`/plugins`、
  `/knowledge`、`/knowledge/:id`、`/knowledge/settings`、`/market`、`/memory`、`/notifications`、
  `/share/:id` 与 `/s/:token`、`/schema-mismatch`、404。
- 管理后台：`/admin` → `monitor`（overview/performance/queue/cache）、`providers`、`users`、`audit`、
  `personas`、`settings`、`shares`、`datastores`（redis / database）、`diagnostics`、`service`、
  `knowledge`、`market`、`deps`（含历史重定向：`dashboard`、`api-keys`、`performance`、`queue`、`cache`、
  `engine-env`、`redis`、`database`）。
- 桌面专属（无路由）：Quick Ask 小窗、托盘/徽标、全局快捷键、通知、自动更新、本地栈管理、设备桥/
  浏览器自动化、Windows Hello/2FA、代码签名与验签流程。
