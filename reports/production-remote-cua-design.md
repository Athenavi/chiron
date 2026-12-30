# Chiron Windows 单机生产版：云端连接、设备桥、内置 cua-driver 与用户授权设计

> 状态：**设计报告，尚未实施**。仓库基线 `gpui-kit` / `1068f37`（调研时工作区另有他人未提交改动，本报告未触碰）。
> 范围：Windows 单机桌面生产版；远程连接、设备桥、内置 cua-driver、统一配置、用户授权、失败关闭、验收与分期。
> 方法：只读检查 Rust 代码、旧 Electron/Vue/Go/Python 代码、契约与 PRD；**未启动服务/编译器/浏览器/CUA，未运行测试**，因此下文所有“现状”均为静态核对，不是运行结论。

## 0. 结论摘要

1. **“只发 Windows 桌面”不消除服务端依赖。** 本地模式与内嵌栈可以在桌面上闭环；但云端/远程模式要求一份可登录、会话/回合/SSE 可用、并且实现设备票证、WebSocket、项目/设备映射、CUA 分发与客户端策略的服务端。这个服务端目前**不存在于 Rust 代码中**；旧 Go/Python 服务端仍保留设备端点，但旧 Electron 桌面已明确把 cloud 模式标为“已废除（当前版本与云端服务端不兼容）”。因此首版远程模式的最大阻塞不是 Windows 桌面本身，而是**远程后端来源与最小契约未定**。
2. **本地模式与云端模式必须是两个清晰的启动分支。** 云端模式不打开 SQLite、不启动内嵌 gateway/agent/provider、不拉 MCP；只创建远程 HTTP/SSE 客户端、凭据存储与设备桥。任何连接失败都不得静默切换到内嵌本地栈。
3. **设备桥只由桌面主动外连；服务端不 inbound。** 继续采用“用户登录 token → 一次性短时票据 → WebSocket”的三段式，但升级为：设备密钥 DPAPI 加密、证明绑定服务地址（audience）、票据不进 URL（握手 `Authorization` + 子协议）、带版本与能力协商的 v2 帧、独立的心跳/读超时/撤销。
4. **CUA 是设备能力，不是服务端能力。** 对 `provider=client` 的项目，cua-driver 只能在用户桌面启动；服务端不得在服务端进程拉起、也不得在设备离线时回落。cua-driver 以固定 `0.73.7` 随包分发，MCP stdio、启动前 `telemetry disable`、版本与哈希校验、工具清单快照、`credential=isolated` 整批拒绝、网络离线整批拒绝。
5. **用户授权必须在设备上闭环。** 服务端不能代替用户同意 CUA。建议采用设备本地 `ConsentGate`：`once` / `session` / `permanent` 三种授权，拒绝即时生效，授权可列出/撤销；“一次性/会话级/永久”都只是**设备授权范围**，不是服务端政策。`credential=isolated`、`network=offline`、无驱动、版本/哈希不符、离线、审批超时一律 fail-closed。
6. **配置必须收口。** 现有 Rust 桌面只有两个扁平字段（`api_base_url`、`request_timeout_secs`），网关又依赖大量 `CHIRON_GATEWAY_*` 环境变量；这不符合新方向。建议把生产可调项统一成带版本的机器配置文件 + 服务端下发、只能收紧的策略文档；环境变量只保留启动路径与密钥引用。模式、服务地址、允许明文、TLS 固定需要重启；超时、CUA 授权范围、策略刷新、更新可热更新。详见 §5。
7. **推荐首版切法（需用户确认）**：远程聊天 + 登录 + 设备票证/WS v2 + 本地 CUA（含授权）+ 设备文件只读 + 设备状态/撤销；文件写回在“服务端写租约 + 设备本地写授权”双门完成后开启；独立的浏览器 DOM 操作延后（浏览器自动化走 CUA）；旧 v1 协议和新服务端都不做无声兼容。若用户要求远程文件/浏览器与 CUA 全量同期交付，必须同时批准服务端项目模型和 WebView2 浏览器的范围。

### 0.1 已核对的关键事实

| 事实 | 证据 |
| --- | --- |
| 旧 Electron 当前版本把 cloud 模式标为“已废除/与云端服务端不兼容”，`resolveMode` 恒收敛到 local，云端登录页已删除 | [main.cjs](../frontend-vue/electron/main.cjs)（文件头、`5795-5800`、`6665`）、[config.cjs](../frontend-vue/electron/config.cjs)（`350-388`） |
| 旧 Go 服务端仍保留设备票证、`/ws/device-fs`、`/v1/device-cua/{id}`、`/v1/device-browser/{id}`；票证是 Ed25519 证明 + 一次性票据，WS 只认 `?ticket=`；旧票据绑定是进程内 TOFU | [device_fs_ticket.go](../internal/api/device_fs_ticket.go)、[device_fs.go](../internal/api/device_fs.go)（`680-753`）、[device_cua.go](../internal/api/device_cua.go) |
| 旧桌面设备密钥是 userData 下的明文 Ed25519 PEM（仅靠 `0600`/ACL），不是 DPAPI；设备 ID 才是无凭据意义的随机标识 | [device-identity.cjs](../frontend-vue/electron/device-identity.cjs) |
| 旧 CUA 是 Electron/引擎内置 MCP 插件；远程时引擎通过设备桥 `op=cua` 把 `tools/list`/`tools/call` 代到桌面；服务端**不**在本地回落 | [device-cua-driver.cjs](../frontend-vue/electron/device-cua-driver.cjs)、[cua_device.py](../python-engine/app/tools/cua_device.py) |
| 旧 `use_capability` schema 固定、无 `required`，无参列表/带参调用；CUA 工具以 `cua-driver_*` 隐藏来源注册，只经它暴露；`credential=isolated`、`network=offline` 都整批拒绝 `cua-driver_*`（含读型） | [use_capability.py](../python-engine/app/tools/use_capability.py)、[isolation_policy.py](../python-engine/app/isolation_policy.py)（`CUA_DRIVER_TOOL_PREFIX`、`network_tool_denial`、`credential_tool_denial`） |
| 旧 MCP 客户端首选协议 `2025-06-18`，stdio 单行上限 8 MiB（cua-driver 的 `tools/list` 超过 64 KiB）、最多翻 50 页；工具安全提示“缺失/矛盾按破坏性处理” | [mcp/client.py](../python-engine/app/mcp/client.py) |
| 旧 cua-driver 固定 `0.73.7`，MIT；随包只带 `cua-driver`、`cua-driver-uia`、`cua-cursor-theme`、许可与通知；不打包 AGPL 的 `cua-perception`、SDK DLL、Node、schemas；启动 MCP 前执行 `telemetry disable` | [builtin.py](../python-engine/app/plugins/builtin.py)、[THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md)、[prepare_cuadriver.py](../desktop-local/scripts/prepare_cuadriver.py) |
| Rust 桌面当前无条件启动 SQLite + 回环 gateway + client；无 cloud 分支；没有 token 持久化；没有 updater；`chiron-platform` 只有 DPAPI secret/paths/单实例/URL 策略，没有自动更新 | [desktop/main.rs](../rust/crates/chiron-desktop/src/main.rs)、[desktop/runtime.rs](../rust/crates/chiron-desktop/src/runtime.rs)、[platform/secret.rs](../rust/crates/chiron-platform/src/secret.rs) |
| Rust gateway 当前没有 device/WS 路由，依赖里没有 axum `ws` 或 tungstenite；`chiron-contract` 的契约虽然列了 `/ws/device-fs`，Rust gateway 并未实现它 | [gateway/router.rs](../rust/crates/chiron-gateway/src/router.rs)、[gateway/Cargo.toml](../rust/crates/chiron-gateway/Cargo.toml)、[contracts/http-routes.json](../contracts/http-routes.json) |
| Rust 工具注册表是静态 `ToolRegistry`，默认空；审批是每 `tool_call` 的一次性票据；**没有** `use_capability`、MCP 客户端、通用能力代理或按设备解析工具 | [engine/tool.rs](../rust/crates/chiron-engine/src/tool.rs)、[gateway/agent.rs](../rust/crates/chiron-gateway/src/agent.rs)、[engine/runtime.rs](../rust/crates/chiron-engine/src/runtime.rs) |
| Rust 已有全局无作用域 `settings` 键值表与读写 API，但目前 gateway 未用；可作为服务端下发策略的持久化起点，但不能把“表存在”当成动态配置已完成 | [store/store.rs](../rust/crates/chiron-store/src/store.rs)（`2063-2114`）、[store/migrations.rs](../rust/crates/chiron-store/src/migrations.rs) |
| Rust 客户端在内存中持有会话 token，网络客户端禁用重定向与代理环境变量（`no_proxy()`）；登录/密码/会话/回合/SSE 接口已存在，但没有 API Key 登录 | [client/client.rs](../rust/crates/chiron-client/src/client.rs)、[client/http.rs](../rust/crates/chiron-client/src/http.rs) |
| 当前本地 owner 免口令引导默认开启，仅按来源回环判断；放在反向代理后时来源是回环代理，这是远程服务端必须显式关闭的危险项 | [gateway/config.rs](../rust/crates/chiron-gateway/src/config.rs)（`DEFAULT_LOCAL_BOOTSTRAP`）、[gateway/router.rs](../rust/crates/chiron-gateway/src/router.rs)（`854-874`） |
| 随包 cua-driver 三件套未压缩合计约 58.5 MB（55.8 MiB），并含实验性 `run_script` 的 QuickJS 引擎；与 PRD 的 Windows 安装包 ≤40MB 目标存在明显张力 | [bundled THIRD_PARTY_NOTICES.md](../frontend-vue/assets/cua-driver/win32-x64/THIRD_PARTY_NOTICES.md)、[PRD §4.2](../docs/prd-gpui-kit-rewrite.md) |
| PRD §10 明确 credentials=isolated 禁用浏览器/代理工具、network=offline 拦截外呼、凭据不落日志/config、唯一入口、审批/密钥/登录/设置写审计；但 DPAPI 凭据托管、MCP/外部插件、设备桥/浏览器自动化仍是未落地项 | [PRD §10](../docs/prd-gpui-kit-rewrite.md)（`295-312`）、[PRD M5](../docs/prd-gpui-kit-rewrite.md)（`373`）、[DSH 跟踪 §4.1](../docs/dsh-visual-redesign.md) |

---

## 1. 目标、非目标与首版范围

### 1.1 目标

- **G-R1 云端/远程模式**：Windows 桌面可切换为连接远端 Chiron 服务；会话、知识库、模型调用在服务端，桌面不启动本地数据库/引擎；账号密码登录，凭据持久化安全，断网/服务不可达可解释、可重试、无静默本地回退。
- **G-R2 设备桥**：用户设备上的项目，其文件、浏览器（首版见 §1.4）与桌面操作通过桌面主动外连的设备桥执行；服务端永远不假设自己能访问该设备路径。
- **G-R3 内置 CUA**：随 Windows 安装包固定分发 cua-driver 0.73.7；用户显式授权后，Agent 可在用户眼前桌面操作应用/窗口；所有调用有审批、撤销、审计与隔离策略。
- **G-R4 配置可运营**：连接、策略、超时、设备桥/CUA 上限、更新行为来自统一配置与后台策略；只有启动定位与密钥引用使用环境变量。
- **G-R5 安全不退化**：与 PRD §10 一致，默认关闭/最小权限、越权/离线/未知一律失败关闭，许可与供应链可核对。

### 1.2 非目标

- 不在本版支持 macOS/Linux 桌面，不做 Web 端的本地设备桥/CUA（Web 端无本机 OS 能力，不能假装有）。
- 不把服务端 CUA（在服务器桌面/无头会话操作）作为 `provider=client` 的回落；不做"服务端代执行用户桌面"。
- 不恢复旧 Electron cloud 客户端、不保留旧数据库（用户已确认无需保留旧库）；旧配置只做只读迁移参考，不承诺旧 cloud 行为。
- 不在首版实现多副本设备连接路由、HA、跨区域调度、第三方 MCP 市场/插件运行时、任意命令/Git 工具、ACL/ADS/硬链接文件桥。
- 不承诺隐藏 cua-driver 的所有网络行为；用固定二进制、版本/哈希校验、遥测关闭与隔离策略把风险限定在已授权场景。

### 1.3 服务端依赖：只发 Windows 桌面 ≠ 只有客户端

用户确认“首版只做 Windows 单机桌面、直接切 main、自签名、仅用 GitHub Release 更新、无需保留旧库”。这些决定解决的是**客户端发布与数据迁移**，**没有**解决远程模式的服务端来源。当前有且仅有以下选项：

| 选项 | 现状 | 需要补的东西 | 评价 |
| --- | --- | --- | --- |
| **A. 旧 Go/Python 服务端** | `internal/api/device_*.go` 有票证/WS/browser/CUA/write-lease；旧客户端 cloud 已标废除，说明“能否兼容”没有结论 | 契约探针：登录/响应包络/会话/回合/SSE 是否与 Rust `chiron-client` 相容；设备 v1 证明与 `?ticket=`；旧服务端是否仍有可用账号/引擎/数据库；无 `/v1/client/config`；旧 Python 引擎的 CUA 依赖 `/v1/device-cua/{projectID}` 与项目 `provider=client` | 可以最快验证，但会绑定旧栈与非 v2 安全语义；**不能未验证就假设兼容** |
| **B. 新 Rust `chiron-server`** | **不存在**（PRD §8.2 明列）；当前只有桌面内嵌 gateway/engine/存储 | 远程 profile、PostgreSQL（或明确的首版 SQLite 单实例方案）、关闭 local bootstrap、设备/项目模型、票证/WS hub、客户端策略、审计、TLS/反代、真实账号体系 | 与重写方向一致，但工作量在桌面之外；必须作为独立里程碑批准 |
| **C. 连接另一台本机/局域网 Chiron 桌面** | 当前 Rust 桌面 gateway **只绑回环**，无远程认证入口；PRD §10 禁止默认暴露网络端口 | 需要新的“服务端/宿主”形态、显式监听与 TLS、账号模型；会违背“桌面默认不暴露”的默认安全姿态 | 只适合开发/演示，不建议作为生产远程模式 |

**建议（需用户拍板）**：把“远程模式”绑定到 **B 的新 Rust 服务端契约**；首版只有在服务端通过能力握手（`/v1/meta` 或等价接口）并提供客户端策略端点后，才启用云端入口。若业务要求马上使用 A，则先做 3–5 人日 spike 验证 A 的登录/会话/CUA 链路，并接受 v1 协议适配与缺口，不得在客户端里静默探测/混跑 A/B。**在服务端来源未定之前，不应把 cloud 入口以“可用”状态发布。**

### 1.4 首版范围建议（请确认）

| 能力 | 首版建议 | 说明 |
| --- | --- | --- |
| 云端启动、登录、token DPAPI、连接设置 UI、错误/离线状态 | **必须** | 没有服务端也能用本地 HTTP stub 验证；需要服务端才可真实登录 |
| 设备身份、票证、WS v2、心跳/重连/撤销、设备状态 | **必须** | 桌面主动外连；与是否有服务端实现解耦验证 |
| 设备文件 **读**（list/stat/read/hash）与根目录授权 | **必须** | 第一版只读，默认关闭写入；路径根由设备本地批准；服务端只拿 `root_id`（见 §3.5） |
| 设备文件写回 / mkdir / 删除 / Git | **后续切片** | 需要服务端写租约 + 设备本地写授权双门、乐观并发与审计；首版不开启 |
| 本地 CUA（cua-driver MCP、工具发现、`use_capability`、授权/撤销、隔离） | **必须** | 先本地模式打通，再接远程 |
| 远程 CUA（服务端引擎经设备桥请求桌面 CUA） | **必须作为产品目标**；可在客户端 CUA 切片之后单独验收 | 依赖服务端项目/设备上下文与远程审批；不可在服务端回落 |
| 设备桥独立 browser DOM 操作 | **不做/延后** | Rust 无嵌入浏览器宿主；首版浏览器自动化用 CUA 操作可见浏览器；若要求 DOM/标签操作，另立 WebView2 宿主项目 |
| 远程会话/回合/SSE/审批（Rust 客户端已有 API） | **必须（服务端实现）** | Rust `chiron-client` 已有 auth/session/turn/SSE 能力，缺的是可用远端服务、token 持久化与云启动分支 |
| API Key 登录 | **首版不做** | Rust 客户端/网关没有 API Key 登录；旧 Go 有 `X-API-Key` 中间件但不是同一契约；如要做，先定义服务端 API Key 认证与撤销 |
| 设备列表/重命名/撤销、客户端策略刷新、更新与打包 | **撤销与策略必须；重命名可延后** | 没有撤销就没有泄露后的恢复路径；没有策略刷新就不能动态运营 CUA |

---

## 2. 云端模式架构与启动流程

### 2.1 配置与模式归属

- 模式 `local | cloud` 是**设备级设置**，真相在机器配置文件（建议 `%APPDATA%\Chiron\config.json`，具体 schema 见 §5），不是用户偏好、不是 localStorage、不是环境变量。模式切换要求重启。
- `cloud` 的关键输入只有：`connection.api_url`、`allow_insecure`、TLS 模式/固定串、请求超时、客户端策略端点（契约固定，不进配置）。token、设备私钥、授权持久化在 DPAPI 存储，不在 config。
- 兼容迁移：现有 Electron `config.json` 的 `mode/apiUrl/allowInsecure`、现有 Rust 桌面的扁平和 `api_base_url/request_timeout_secs` 只作为**只读迁移建议**；不自动激活 cloud（尤其旧 cloud 已废除），不自动继承旧库；`allowInsecure=true` 必须重新确认。配置损坏不能被当作“默认 local”静默启动，进入恢复界面（见 §2.3/§5.8）。

### 2.2 启动状态机

```text
读取 bootstrap（config 路径/数据目录，仅 env）
  → 读取并校验 config（失败：备份 + 恢复界面，不选任何后端）
  → 首启/无模式：模式选择页
      ├─ local  → SQLite → 内嵌 gateway/engine/workspace → 回环 client → 现有 AppShell
      └─ cloud  → 校验 api_url/传输安全 → 不打开 SQLite、不启 gateway/engine/provider/MCP
                   → 构造 HttpChironClient(remote) + CredentialStore + DeviceBridge 客户端
                   → 探测 /v1/meta（或能力端点）/healthz（超时有限、可取消）
                   → 重定向 LoginPage（仅密码；无 local bootstrap 按钮）
                   → 登录成功：保存 token(DPAPI)，启动设备桥，拉取客户端策略
                   → 进入现有页面，但只走远端 client；后台维护策略/设备连接状态
```

- `cloud` 必须在代码路径上**不调用** `ServiceRuntime::start`、`SqliteStore::open`、`AgentService::build`、provider 解析、MCP 发现。现有 [desktop/main.rs](../rust/crates/chiron-desktop/src/main.rs) 和 [desktop/runtime.rs](../rust/crates/chiron-desktop/src/runtime.rs) 需要新增顶层模式分支，而不是“启动后再忽略本地服务”。
- 单实例锁仍在（避免同一数据目录同时跑两个模式）；cloud 模式下锁和数据目录仍归当前 Windows 用户。
- 启动探测不应阻塞 UI 线程（现有 `UiRuntime`）；所有网络失败在有限超时后进入可重试状态。不要因服务器不可达而显示空成功页面。

### 2.3 登录、凭据与离线

- **登录**：远程只提供账号密码（现有 `ChironClient::login`）；cloud 模式隐藏 `bootstrap_local` 并拒绝 `local owner` 逻辑。服务端必须自行禁用本地免口令引导（见 §2.6）。登录失败不区分“账号不存在/密码错误”，429 展示重试时间；不把服务器原文透传到 UI 日志。
- **Token 持久化**：新增 `TokenStore` 抽象给 `chiron-client`（桌面注入 DPAPI 实现，wasm 用内存实现）。键按 `base_url` 的完整规范化值（scheme+host+port+path）哈希，写入 `chiron-platform` 的 `DpapiSecretStore` 用户范围，禁止机器范围；`config.json` 永不写 token。token 变更/401/登出/切换服务地址时删除或失效对应项。恢复 token 后用 `GET /v1/auth/session` 验证，失败回登录页。
- **切换 API URL**：先停设备桥并拒绝新 CUA 请求，再保存新 URL/清旧 token/重启；旧授权不会跨 server 生效。服务地址的同源判断禁止仅看 host（不同 path 的实例也可能不同）——绑定完整 base URL。
- **离线**：没有本地栈回退。未登录 → 登录页 + 服务器不可达提示；已登录但离线 → 保留已加载的只读视图/在内存中的连接状态，所有写操作失败并明确 `server_unreachable`；不打开本地会话数据库，不排队发送写请求到重连后的服务器（除显式用户重试的幂等读）。服务端 401（token 失效/被撤销）一律丢弃 token 回登录页；设备桥同时停止。
- **401与撤销**：客户端 API 401 与设备票证 401/403 语义区分：前者登录失效，后者设备被撤销/票据被拒。二者都要可观测，不能互相覆盖为“重试”。

### 2.4 UI 入口与状态

- **首启/模式选择**：新增模式选择（本地 / 连接服务器），从当前 `AppShell` 启动前展示；模式切换只从设置页触发并二次确认，保存后重启。
- **连接设置**：新增独立 `ConnectionSetup` 页面或 Settings 的“连接”区块，**在登录前可达**（否则 URL 写错会锁死）。字段：API URL、“允许明文非回环连接”（默认关，需显式勾选并理解警告）、测试连接；测试只做有限超时探测，不发送 token；保存前校验 URL。成功后提示重启（模式/URL/明文/TLS 变更均需重启）。
- **Settings**：新增“连接与设备”区块：模式、服务器地址、连接状态、设备桥状态（未登录/连接中/在线/被撤销/离线/版本不兼容）、CUA 开关与授权管理（列出 `once/session/permanent` 授权、撤销、清空永久授权）。现有 Settings 目前只接主题/语言/账户（[settings.rs](../rust/crates/chiron-ui/src/pages/settings.rs)），需扩展数据源，不把网络/设备代码放进 `chiron-ui`；用 trait/回调注入。
- **LoginPage**：cloud 下隐藏本机 owner 按钮（[login.rs](../rust/crates/chiron-ui/src/pages/login.rs) 目前包含该入口）；显示服务器 origin、连接错误分类、重试与“更改服务器地址”。
- **可见的 CUA 状态**：托盘/标题/设置显示“Agent 正在控制桌面”，提供显式停止；不要在未经授权时静默显示可用。授权提示必须在设备前景显示（见 §4.5）。

### 2.5 错误语义（稳定分类优先，HTTP 细节次要）

| 场景 | 分类示例 | UI 行为 | 禁止 |
| --- | --- | --- | --- |
| 配置损坏/未知 schema | `config_invalid` | 备份并进入恢复，不默认 local/cloud | 静默回退、重置用户配置 |
| URL 非法/缺 host/含 userinfo/query | `config_url_invalid` | 就地字段错误，不保存 | 自动纠正到另一个主机 |
| 非回环 http 且未允许 | `insecure_transport_required` | 展示需显式允许的说明 | 默认放行或发 token |
| TLS 校验失败 | `tls_verification_failed` | 显示证书错误，可改配置；不提供“忽略证书” | 把 allow_insecure 当忽略 TLS |
| 服务器不可达/超时 | `server_unreachable` / `server_timeout` | 重试、改地址；保留登录页 | 静默切换本地栈、循环重连风暴 |
| 登录失败/限流 | `invalid_credentials` / `rate_limited` | 通用错误；429 显示等待 | 泄露账号是否存在、token |
| 服务器版本/能力不兼容 | `server_incompatible` | 阻止 cloud 使用，提示升级服务端 | 继续发送请求、猜 API |
| 设备未登录/离线/撤销 | `bridge_not_signed_in` / `device_offline` / `device_revoked` | 设备状态与操作错误；撤销后停止重连 | 服务端本地执行、对写操作自动重试 |
| 策略过期/无效 | `client_policy_stale` / `client_policy_invalid` | 禁止 CUA 与设备写；提示重连/刷新 | 使用默认“全开”策略 |
| CUA 不可用/被拒 | `cua_*`（见 §4.7） | 明确原因、授权入口 | 静默跳过工具或落服务端执行 |

### 2.6 远端服务端的最小契约（客户端视角）

以下是新 Rust 服务端必须满足、客户端可以据以写 stub/集成测试的最小集合；**除标注“已存在”的 Rust gateway 端外，均为待实现契约**：

1. `POST /v1/auth/session`、`GET/DELETE /v1/auth/session`：密码登录/会话/登出（现有 Rust gateway 和 client 已存在）；远程 profile **强制 `local_bootstrap=false`**。当前 `DEFAULT_LOCAL_BOOTSTRAP=true`，且回环判断在反向代理后不可靠（代理地址是回环），所以不能只靠“非回环拒绝”；远程部署必须从配置/构建 profile 关闭，并审计。
2. 现有会话/消息/回合/审批/取消/SSE 路由与 `ChironClient` 方法（Rust gateway 已有基础；远程需持久化与真实账号/RBAC；见 [PRD §5.4](../docs/prd-gpui-kit-rewrite.md)）。
3. `GET /v1/meta`（名称可定，**当前不存在**）：无需登录、只返回 `server_version`、`protocol_min/max`、`features`（如 `device_bridge_v2`、`cua_remote`、`client_config`）、`min_client_version`。客户端在进入 cloud 前验证；缺该端点或 `device_bridge_v2` 的服务器不得开放设备桥/CUA。
4. `GET /v1/client/config`（**当前不存在**）：认证后返回 §5.3 的客户端策略（含 revision、限制项）；未认证不返回。缺失/5xx/超时按 §5.7 失败关闭。
5. `POST /v1/device-fs/ticket` + `GET /ws/device-fs` 升级版：见 §3。票据接口走 Bearer，WS 握手用一次性票据；服务端必须支持 v2 证明、设备绑定、撤销。
6. `GET /v1/devices`、`DELETE /v1/devices/{id}`（**当前不存在**）：列出/撤销当前用户的设备；撤销后关闭连接，后续票证 401/403，客户端停止重连。没有它就无法从服务端撤销一台失窃设备。
7. 项目/设备绑定契约（**当前不存在，服务端里程碑**）：至少一个项目/会话上下文能把 `device_id + root_id` 绑定到 `provider=client` 的项目，供文件桥与 CUA 使用；具体路由在服务端设计时冻结。服务端不得把任意绝对路径作为“root”持久化后无条件下发（见 §3.5 的 `root_id` 建议）。
8. 远程服务端自身：TLS/反向代理、真实账号、登录限流（跨实例）、审计、数据持久化。团队 PostgreSQL 目标仍按 PRD；若首版只能用 SQLite 单实例验证，必须标明不是完整团队生产后端。

---

## 3. 设备桥

### 3.1 设备身份

- **设备 ID**：每个 Windows 用户、每个安装生成随机 UUID（或 128-bit 随机值），作为**标识**持久化；可在服务端按 `(tenant,user,device_id)` 展示/撤销。它不是凭据。
- **设备密钥**：每设备生成 Ed25519 密钥对。私钥用 DPAPI 用户范围加密存储（复用 [platform/secret.rs](../rust/crates/chiron-platform/src/secret.rs) 的 `DpapiSecretStore`，键独立于 token），不再沿用旧 Electron 的明文 PEM；每次加载只在内存持有，禁止写入日志/崩溃报告/config。
- **设备证明 v2**：签名文本至少包含 `chiron-device-proof/v2`、`device_id`、`audience`（规范化后的 API base URL）、`issued_at`、`nonce`；字段顺序固定、换行分隔。`audience` 防跨服务器重放；`nonce` 由客户端 CSPRNG 生成；`issued_at` 允许窗口建议 ±5 分钟。服务端以 `(tenant,user,device_id)` 首次绑定 `key_id`（SPKI SHA-256 前 16 字节 hex），后续公钥变化拒绝，不靠“可猜测的 device_id”授权。
- **撤销/重置**：服务端撤销 device 后该设备的票证和 WS 全部失败/关闭（HTTP 401/403，WS close code 4401/4403 或 v2 自定义 close reason）；客户端把状态置为 `revoked` 并停止重连，直到重新登录或用户明确重置设备身份。重置身份生成新 device_id/key，不沿用旧绑定；服务端旧记录留待用户撤销。
- **权限边界**：DPAPI 只保护跨 OS 用户/静态文件；同一 Windows 用户下的恶意进程仍可解密。不要把它宣传为对同用户恶意软件的隔离。数据目录权限仍需收口到当前用户（Rust 侧 ACL 加固尚未实现，作为发布门禁）。

### 3.2 登录、配对与票证

- 设备**不单独做一套账号配对**：先用用户登录 token 认证，再申请设备票证，首次绑定公钥（TOFU）。这沿用旧栈；若要“新设备必须服务端显式批准”是更高安全等级，列为后续增强。首版用 TOFU + 显式设备列表/撤销，并在 UI 中展示新绑定的设备/时间。
- `POST /v1/device-fs/ticket`（建议沿用路径，协议升级）：
  - 头部 `Authorization: Bearer <会话 token>`；请求体带 `bridge_version:2`、`device_id`、证明字段（`version/nonce/issued_at/audience/signature/public_key/key_id`）；token 不得放在 body/URL。
  - 服务端校验：token 可解析且用户 active；证明签名、版本、时钟窗口、nonce 未复用；`(tenant,user,device)` 已绑定 key 一致；设备未撤销。首次绑定记录持久化（不是旧栈的进程内 map）。
  - 票据为 ≥128-bit CSPRNG 随机值，服务端**只保存哈希**，TTL ≤60 秒、一次性、内存存储（单实例）；多副本路由不在首版。票据记录包含 tenant/user/device/key_id/token_digest 或撤销代次。票证签发/拒绝写审计（不含票据值）。
  - 返回 `{ticket, expires_in, protocol:2}`；不返回设备密钥/其他用户信息。错误对无效/过期/已用不区分（除撤销可按产品语义明确返回 401/403，客户端需能区分已撤销以停止重试；服务端内部可记审计）。
- **WS 鉴权**：v2 握手使用 `Authorization: Bearer <一次性票据>` + `Sec-WebSocket-Protocol: chiron-device.v2`（客户端提供，服务端只选 `chiron-device.v2`）。票据不进入 URL/查询串；服务端日志不得记录 Authorization/查询串。拒绝旧 `?token=`；v2 不接受 `?ticket=`。旧 v1 的 `?ticket=` 只在显式旧服务端适配器下使用（见 §3.7）。
- **连接生命周期**：票据换取连接后立即作废（即使握手失败重试要重新申请）；同一 `(tenant,user,device)` 只保留一条 v2 连接，新连接替换旧连接时旧连接关闭并将在途请求以“离线/连接被替换”失败，不能串到新连接；回包只发回收到请求的那条连接（旧实现已踩过此坑，见 [device-fs.cjs](../frontend-vue/electron/device-fs.cjs)）。
- **token 撤销**：票据签发后 token 被登出/改密/撤销时，WS 必须被服务端关闭。票据里只存 token 摘要时，服务端需要能在连接期间验证该摘要仍有效（AuthStore 需要摘要查询或用户撤销代次/epoch；当前 Rust AuthStore 只有 raw token resolve/revoke，需新增接口）。这是 v2 契约的一部分，不能只在下次票据申请时才生效。

### 3.3 WebSocket 协议 v2（建议）

v1 使用裸 `{id, op, ...}` 与 `data_b64`，回包 `{id, ok}`；v2 需要版本、能力、请求/响应/事件和错误码，避免静默混用：

```text
握手：GET /ws/device-fs  Upgrade: websocket
      Authorization: Bearer <ticket>
      Sec-WebSocket-Protocol: chiron-device.v2

Server→Client hello: {
  "v": 2, "type": "hello", "protocol": 2,
  "heartbeat_ms": 30000, "max_message_bytes": 1048576,
  "policy_revision": "7",
  "capabilities": ["fs.read", "cua", "client_config"]
}
Client→Server ready: {
  "v": 2, "type": "ready", "protocol": 2,
  "device_id": "…", "client_version": "V2.270101.1",
  "cua": {"version": "0.73.7", "tools_revision": "cua-0.73.7-…"},
  "capabilities": ["fs.read", "cua"]
}
Server→Client request: {
  "v": 2, "type": "request", "id": "<128-bit random>",
  "op": "fs.read", "deadline_ms": 15000,
  "project_id": "…", "root_id": "…", "params": { … }
}
Client→Server response: {
  "v": 2, "type": "response", "id": "<same>",
  "ok": true, "result": { … }
}
Client→Server error: {
  "v": 2, "type": "response", "id": "<same>",
  "ok": false, "error": {"code": "fs.outside_root", "message": "…"}
}
Client→Server event: {"v": 2, "type": "event", "event": "cua.grant_changed" | "bridge.status", "data": {…}}
```

- 请求 `op` 白名单：`fs.read`、`fs.list`、`fs.stat`、`fs.hash`、`fs.walk`（首版只读）；`cua.list`、`cua.call`；`cua.consent` 如需独立远端审批；`browser.*` 延后。`fs.write`/`mkdir`/`rename`/`remove` 是后续受双门控制的能力，不因收到就执行。
- 错误对象稳定 code（`fs.not_found`、`fs.outside_root`、`fs.too_large`、`cua.consent_denied`、`cua.timeout`、`device.offline`、`protocol.unsupported` 等），不返回堆栈/绝对路径/原始 args。
- 限制：`max_message_bytes` 1 MiB 起步（大文件读走分块或受控 base64/二进制帧，后续实现；首版 `fs.read` 8 MiB 上限与消息上限需定一个可行组合，不能一边设 8 MiB 读取上限一边只允许 1 MiB 消息）；同设备 CUA 调用串行（最多 1 个在途），文件操作可有界并发；请求 id 由服务端生成，客户端只按当前连接 id 回包。
- 兼容填充：v2 明确把 JSON 参数放在 `params`，不再要求 `data_b64` 包裹；CUA 的 tools/list 结果可能很大（旧实测超过 64 KiB），stdout/WS 两侧都要有 >64 KiB 的读取上限（建议 8 MiB 行/消息上限，但 WS 消息上限另设/分页），不能沿用 64 KiB 默认。

### 3.4 心跳、断线与重连

- 服务端每 `heartbeat_ms` 发 WebSocket Ping（或 v2 应用层 ping），客户端自动回 Pong；读超时建议 `3 × heartbeat`（旧值 30s/90s），任何入站帧/分块读取续期；大文件/长操作期间不因“无回包”误判离线（旧 [device_fs.go](../internal/api/device_fs.go) 已踩过整条读超时的坑）。
- 客户端另有自己的重连退避：初始 3s，指数到 30s，封顶，加 ±20% 抖动；成功连接清零；网络错误/服务端 5xx/超时重试；`401/403`、`device_revoked`、`protocol_unsupported` 停止重连并显示状态。最大在途请求超时与服务器端超时匹配（服务端略长于设备侧，旧经验：设备 40s < 网关 45s < 引擎 50s 之类的层次），客户端先给出可读超时。
- 断线时在途请求：**不自动重试**，服务端返回 `device_offline`/`connection_lost`；写/CUA 等副作用操作可能已执行但结果未知，不能重放。UI/agent 必须看到这种不确定性。恢复连接后重新 `hello/ready`，重新拉工具清单；旧工具清单删除。
- 服务端将设备视为离线后，不得把后续请求排入长期队列；只允许极短（例如 ≤2s）等待重连的读请求，或直接失败并提示。
- 可选：设备侧在系统睡眠/锁屏时主动断开；恢复后重连。锁屏期间的 CUA 调用必须失败（见 §4.5）。

### 3.5 文件桥最小范围与安全边界

- **根授权**：服务端不得直接指定任意绝对路径作为根。建议客户端先在本地用原生目录选择器让用户批准目录，生成不透明 `root_id = base32(SHA-256("chiron-root/v1\0" + canonical_path_utf8 + "\0" + device_key_id))`（不可逆、不泄露路径），把 `root_id` 和显示名（basename）绑定到服务端项目；服务端后续请求只带 `root_id` + 项目内相对路径。设备本地维护 `root_id → canonical_path` 授权表（持久化、可撤销、按 server base URL 绑定）。旧服务端传绝对 `root` 的模型不沿用。
- **路径**：每个操作在设备端 `canonicalize`/realpath 后校验必须在已批准根内；禁止词法回退；拒绝 symlink/junction 逃逸；UNC/网络路径默认拒绝；拒绝对 drive root、`%WINDIR%`、Program Files、System32、用户 profile 根等系统/敏感目录授权（至少需要额外高摩擦确认）；大小写、长路径、`\\?\` 前缀、ADS、硬链接统一在设备端处理，不能只在服务端校验。
- **首版只读 op**：`stat/list/read/hash/walk`；`read` ≤8 MiB（需配合 WS 消息分块/二进制通道），`list` ≤500 项，`walk` ≤5000 文件且不读内容，跳过 `node_modules/target/dist/build/vendor/__pycache__` 等噪声目录（可配置为抑制列表，不是安全边界）。不实现 `remove/rename` 递归、`acl_get`、`ads_*`、`hardlink`、`git`（旧栈这些能力有历史复杂度，首版不做）。
- **写入（后续）**：必须同时满足：服务端项目写租约（默认只读；租户级总闸；授予/撤销审计，旧 [device_write_lease.go](../internal/api/device_write_lease.go) 的语义可参考）+ 设备本地对该 `root_id` 的写授权（用户确认）+ 设备端原子写（临时文件 + rename）与 `expected_hash` 乐观并发；删除/重命名/目录递归需要独立审批。仅服务端租约不够（被攻陷的服务端可以伪造租约），仅本地授权也不够（服务端应有停止能力）。
- **浏览器**：旧 device-browser 依赖 Electron 的 `WebContentsView`，并通过 CSS/text/role 选择器执行 DOM 级操作（[device-browser.cjs](../frontend-vue/electron/device-browser.cjs)）。Rust GPUI 当前没有浏览器宿主，首版不实现该 op；浏览器自动化用 CUA 操作系统可见浏览器，或单独立项引入 WebView2 宿主并重新设计 DOM 通道。设备桥协议可保留 `browser` op 名但返回 `unsupported`。
- **CUA**：通过 `cua.list/cua.call` 进设备本地 cua-driver；不因项目根授权而绕过 CUA 自身授权。CUA 不要求 root，但需要项目/设备上下文与本地同意（§4.5）。
- **审计/信息最小化**：设备只回传请求结果；服务端不落绝对路径（用 root_id/相对路径）、不落屏幕内容/截图审计。错误只含稳定 code 与简短消息。

### 3.6 Rust 侧模块/路由/API 分工（建议，均未实现）

| 位置 | 职责 |
| --- | --- |
| 新增 `chiron-device`（或 `chiron-contract` + 拥有网络/服务端实现的 crate；不建议塞进 UI） | v2 帧、证明 v2、票证类型、`DeviceHub`/连接表、客户端桥接与退避、根授权存储、`fs.*` 请求类型、错误码；分 feature：`client`（桌面）与 `server`（gateway）。依赖含 `ed25519-dalek`、`sha2`、`base64`、`getrandom`、WebSocket 库（gateway 侧建议 axum `ws` feature，桌面侧建议 tokio-tungstenite/合适实现），需走 cargo-deny/许可审查；**当前均无** |
| 新增 `chiron-cua`（也可先作为 desktop 模块起步） | MCP stdio 客户端、cua-driver 启动/遥测关闭/版本哈希/工具清单；风险分类与本地 `ConsentGate`；不依赖 `chiron-ui`/`chiron-gateway`；不应被服务端编译链接 |
| `chiron-desktop` | 模式启动分支；`CredentialStore`（DPAPI token）；设备桥任务（读取 token 通过 client，不复制 token 到别处）；CUA host 与本地 consent prompt 及 UI 事件；停止/重启/锁屏处理；更新入口（后续） |
| `chiron-gateway` | 远程 profile 挂载 `POST /v1/device-fs/ticket`、`GET /ws/device-fs`、`GET /v1/devices`、`DELETE /v1/devices/{id}`、`GET /v1/client/config`、`GET /v1/meta`；给 engine 提供 `DeviceHub` 句柄；本地桌面内嵌 gateway **不挂载**这些设备入口（不暴露监听口）。依赖 `chiron-device`（server feature）。 |
| `chiron-engine` | 新增通用能力层：`CapabilityDescriptor`、`CapabilityProvider`、`use_capability` 工具（固定 schema）；CUA 工具不经静态 `ToolRegistry` 注册到模型可见列表；按回合作用域解析设备能力；不 spawn 任何进程。 |
| `chiron-client` | 增加设备票证申请方法（使用内部 token，避免为 bridge 导出裸 token）；增加登录/登出/401 的凭据持久化回调接口；增加 `/v1/client/config`、设备列表方法（若 UI 需要）。 |
| `chiron-ui` | 仅新增页面/状态与 Consent 对话框，通过 trait/事件调用 desktop；不依赖 store/platform/engine/device/MCP。 |
| `chiron-platform` | 复用 `DpapiSecretStore`；新增当前用户 ACL 加固/DPAPI 数据目录约定（当前未实现）；进程树/Job Object、更新与签名在后续切片加入。 |

关键 trait 建议（概念，名称可在实现时调整）：

```rust
pub trait CapabilityProvider: Send + Sync {
    fn list(&self, scope: &CapabilityScope) -> CapabilityFuture<Vec<CapabilityDescriptor>>;
    fn call(&self, scope: &CapabilityScope, name: &str, arguments: Map<String, Value>)
        -> CapabilityFuture<CapabilityResult>;
}

pub struct CapabilityScope {
    pub tenant_id: i64, pub user_id: String, pub session_id: String,
    pub project_id: Option<String>, pub device_id: Option<String>,
    pub network: NetworkPolicy, pub credentials: CredentialPolicy,
    pub turn_id: String,
}

pub enum GrantScope { Once, Session, Permanent }

pub trait ConsentGate: Send + Sync {
    // 必须在设备本地 UI 决策；服务端/远程 UI 不能代替
    fn decide(&self, request: ConsentRequest) -> ConsentFuture<ConsentDecision>;
}
```

- 路由鉴权统一在 gateway middleware；engine 不直接对外。桌面端 cloud 模式**不监听端口**；本地模式仍只有随机回环端口。
- 服务端 engine 与 gateway 同进程时，CUA/文件请求经进程内 `DeviceHub`，不经公网 HTTP；若未来 engine 拆进程，继续使用内部 token 的 `/v1/device-cua/{projectID}` 等内部端点，但这些端点不得暴露给桌面/公网（旧 [device_cua.go](../internal/api/device_cua.go) 的 internal-token 模式只能作为内部细节，不是客户端契约）。

### 3.7 旧协议迁移策略

- **默认只做 v2**：新桌面、新 Rust 服务端只实现 v2。没有“先尝试 v2，失败再降级 v1”的隐式回退；能力握手失败就禁用设备桥并显示 `server_incompatible`。这避免降级到 URL 中的票据、base64 裸帧和无 audience 的证明。
- **旧 Go 服务端若被选为后端**：增加显式 `legacy_device_v1` 兼容适配器（客户端 feature/构建期启用或连接设置中的“旧服务端兼容模式”，由服务端能力声明决定），复刻旧 `device-fs.cjs` 的票证 v1、`?ticket=`、`data_b64`、`op=cua/browser` 语义；安全上仍用 DPAPI、TLS、本地 consent（如果旧服务端不支持 `client/config`，本地策略默认更严），但需要接受旧协议已知限制：票据在 URL、无 audience、旧服务端绑定可能在进程内存、旧服务端写租约在 Redis、旧浏览器依赖 Electron。适配器不能成为默认路径，且不得把 v2 能力伪装成可用。
- **旧库**：按用户决定不迁移；旧 Electron 设备身份/凭据不导入。设备列表/票据由新服务端从零建立。
- 若用户选择 A 旧服务端，必须先做“旧服务端是否仍能完成 Rust client 登录/会话/回合 + 设备 CUA”的契约探针；不要依据旧文件存在就认为可联调（旧桌面 cloud 已废除是反证）。

### 3.8 本地 stub 可以验证的边界

可以用进程内 Rust stub（测试用 Axum 服务）验证，不需要真实远端服务端：
- 云端启动分支（stub 提供 `/v1/meta`、`/v1/auth/session`、会话/回合/SSE 最小响应、`/v1/client/config`、ticket/WS），断言 cloud 模式不打开 SQLite/不启动内嵌 gateway；
- 票证、证明、WS hello/ready、心跳、重连、撤销、单连接替换、在途请求失败、消息大小；用测试密钥/证书（rustls 测试 CA）；
- 设备文件根授权/路径逃逸（Windows 真机或平台测试）、只读上限、本地 CUA 的 MCP 假进程（模拟 `tools/list/tools/call`、>64 KiB 行、分页、超时、崩溃、`telemetry disable` 失败）；
- 授权状态机、策略收紧、隔离/离线拒绝、审计脱敏、本地审计文件；服务端审计可用内存 store 或 SQLite 测试库。

不能用 stub 替代：
- 旧 Go 服务端真实登录/设备协议兼容性；真实 Rust 服务端多租户/RBAC/PostgreSQL 行为；
- 真正 cua-driver 对 Windows UI/UIA/键鼠的动作、锁屏/提权/UAC/多显示器/DPI；真实 DPAPI + ACL 在目标机器上的行为；
- 真实 TLS/反向代理/代理下的票据与 WS、GitHub Release 下载与签名、自签名安装器/SmartScreen/升级。

---

## 4. CUA 与 cua-driver

### 4.1 版本、许可、分发

- 固定 `0.73.7`，来源 `trycua/cua` 的 `cua-driver-rs-v0.73.7` release 资产，SHA-256 校验；仅随包 **MIT 运行时最小集**：`cua-driver.exe`、`cua-driver-uia.exe`、`cua-cursor-theme.exe`、`LICENSE`、`THIRD_PARTY_NOTICES.md`。不打包 `cua-perception`（AGPL-3.0-only）、SDK DLL、Node、schemas（与 [prepare_cuadriver.py](../desktop-local/scripts/prepare_cuadriver.py) 和 [THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md) 一致）。
- 新 Rust 安装器沿用该布局（例如 `resources/cua-driver/win32-x64/…`）；旧的 `desktop-local/scripts` 与 `frontend-vue/assets` 会随 B2/B6 退出，新的构建脚本/xtask 要由 Rust/CI 拥有，不能依赖即将删除的 Python 脚本。
- **完整性**：构建期从固定 release 验证 SHA-256 并生成嵌入清单（文件大小/SHA-256）；发布打包后再次校验；运行时首次使用前校验随包文件哈希与版本（可接受每进程一次，避免每调用 34MB 重算）。校验失败不启动，提示重装。**不接受环境变量/服务端指定二进制路径**；生产只解析安装目录内固定相对路径。开发/测试用构建期 injection 或测试 feature，不进生产配置。
- 升级只随应用更新（cua-driver 版本属于应用构件，服务端不能下发二进制/版本）。工具清单（`tools/list` 的本地名、schema、风险标签）在每次固定版本升级时由 CI 生成快照并人工审核，随版本分发；运行时只接受清单内工具与 schema，未知工具拒绝。**已知 0.73.7 包含实验性 `run_script`（QuickJS）**，必须默认拒绝或至少单独列为高风险、需要独立授权；任何脚本/代码执行、shell、任意 URL 下载/安装类工具都要静态审查后再决定是否开放。
- **包体冲突**：三个可执行文件未压缩约 58.5 MB（55.8 MiB）；PRD §4.2 的 Windows 安装包 ≤40 MB 目标必须在 M1 重新量测/重定基线，不能一边承诺该目标一边无条件内置完整 cua-driver。内置是产品决定，则接受目标调整或评估安装器压缩/按需组件（后者破坏“内置离线可用”）。这是发布范围决策，不是实现细节。
- **进程/资源**：CUA 懒启动；`cua-driver` 与 `cua-driver-uia` 属于子进程树，用 Job Object/进程树终止；空闲 `idle_shutdown_secs`（默认 300s）回收以回归“空载单进程/内存”目标。首版不随开机常驻 CUA。

### 4.2 MCP stdio/JSON-RPC 客户端

- 传输：仅 stdio；子进程参数固定 `mcp`；协议首选 `2025-06-18`，兼容列表与旧 MCP 实现相同时可协商向下（`2025-03-26`/`2024-11-05`），服务端答复未知版本则拒绝。发送 `initialize`（`clientInfo` 为 Chiron，`capabilities:{}` 或最小能力）→ `notifications/initialized` → `tools/list`（游标分页，最多 50 页）→ `tools/call`。
- 帧：换行分隔 JSON-RPC；stdout 单行上限 8 MiB；超过则关闭并报 `cua.protocol_line_too_large`，不能沿用 64 KiB 默认。JSON-RPC id 为整数/字符串，匹配在途请求；对通知/无 id 响应忽略但只记受控日志；对 server→client 的 `sampling/createMessage`、`elicitation/create` 等请求回 `-32601`，不把模型/用户界面能力暴露给 cua-driver。JSON 解析错误、未知 method、非对象 result 均视为协议错误。
- `tools/list` 结果：只取 `name/description/inputSchema/annotations` 的受控字段；`inputSchema` 必须是 JSON 对象；记录 `nextCursor` 限页；工具名重复、空名拒绝/去重策略固定并审计。annotations 只作为提示，**不能**把 `readOnlyHint=true` 当作 CUA 安全依据（屏幕/键鼠可造成任意影响）；所有 CUA 工具按敏感设备操作处理。
- 取消/超时：对 `tools/call` 使用单次超时，不自动重试；超时后发 MCP `notifications/cancelled`（如实现支持）并终止/重启子进程，因为桌面动作可能已经发生。stdin 写失败/子进程退出 → 所有 pending 失败，设置不可用状态并按退避重启一次（不带自动重放）。
- `telemetry disable`：在每个 app 进程首次启动 cua-driver 前执行一次（参数 `telemetry` `disable`，无 shell、`windowsHide`、最小环境、超时 5s），成功后才允许 MCP；失败 → `cua.telemetry_disable_failed` 且不启动（比旧实现“失败不阻塞”更严，符合“启动前遥测关闭”；需用户确认此 privacy-first 语义）。版本固定的前提下，失败通常意味着二进制损坏/被替换，此时拒绝合理。子进程环境最小集，不继承服务端密钥；默认不允许它继承 agent/provider env。
- 版本探测：`cua-driver --version` 或构建期清单；以随包版本与哈希为准，不能仅相信运行时自报；日志中不记录环境变量/凭据。

### 4.3 进程生命周期

- 单实例懒启动（首个需要 CUA 的回合/工具发现时），在应用退出/从托盘退出/切换模式/设备桥停止/授权全部撤销时，优雅终止并杀进程树；不允许孤儿 UIA helper。
- 失败重启：仅当无在途调用且用户允许时重启，最大频率限制；崩溃后的 pending 全部失败。
- 不继承管理员权限：如果 Chiron 自身以管理员/Elevated 身份运行，CUA 会继承高权限（Windows Job 不能降低完整性）。**建议默认拒绝启动 CUA 并说明原因**，要求用户以普通权限运行；是否允许“管理员模式下 CUA”由用户决策（不推荐）。
- 锁屏/安全桌面（UAC 提示、Winlogon、Credential UI）期间禁止调用；cua-driver 对这些界面的 UIA 输入应失败或无法访问，不能尝试绕过。系统会话锁定/切换时需要停止在途动作并要求用户重新授权/解锁后重试。
- MCP 进程只由桌面 CUA host 管理；Gateway/Engine 不持有其 PID，不允许服务端“重启/替换驱动”。

### 4.4 工具发现与 `use_capability` 式渐进披露

- `use_capability` 是模型可见的**唯一稳定代理工具**，schema 固定：`{capability?: string, arguments?: object}`（无 required，无参列出当前作用域可用能力；带参调用）。不能把 CUA 工具/参数动态塞进该 schema，否则请求工具集随设备/插件变化而漂移（旧 [use_capability.py](../python-engine/app/tools/use_capability.py) 的固定 schema 理由仍然成立）。
- 与旧实现差异：CUA 工具永不注册进全局 `ToolRegistry` 的可见定义；使用 `CapabilityProvider` 按 `(tenant,user,session,project,device)` 解析；`use_capability` 在列能力时只返回当前 scopes 可见的 CUA 工具（含紧凑短描述/schema 摘要），调用时再次校验作用域（项目/设备/策略/授权）。
- 命名：能力名沿用 `cua-driver_<localName>`（例如 `cua-driver_click`），避免与内置工具冲突；如果 cua-driver 的本地名本身已含前缀，去重。内置工具不经 `use_capability` 调用；未知能力、跨作用域、已停用/被服务端策略禁止的工具明确拒绝，错误进模型作为错误结果（不泄露内部路径）。
- 发现时机与缓存：回合开始/实际首次 CUA 调用时对当前 client 项目+设备做 `tools/list`；缓存键包含 `(tenant,user,device,project,policy_revision,cua_generation)`，TTL/策略变化/重连/子进程重启使缓存失效；设备离线时清单为空，不沿用上一个设备的清单（旧 [cua_device.py](../python-engine/app/tools/cua_device.py) 的范围代际/卸载逻辑可作为参考，但不要复制其进程级全局状态）。同一轮/会话里工具清单稳定；新工具下一轮出现。
- 服务端绝不因为无法识别/离线而把 CUA 调用转给本机或其他设备；设备按 `device_id` 精确匹配，项目按 tenant/user 隔离（跨用户 404）。

### 4.5 用户授权与审批（核心）

**两层必须分清：**

1. **服务端工具/模型审批**：防止模型误用、让用户看到即将执行的动作；不能代替设备同意；云端 Chat 的普通 `tool_approval` 机制可展示状态，但不得成为 CUA 唯一的“同意”来源。
2. **设备本地授权/同意**：设备所有者对“这台机器可被这个服务/会话的 Agent 控制”“允许哪些 CUA 工具、持续多久”的授权。它必须由桌面本地前景 UI 做出，最终由设备进程校验；服务端只能请求，不能授予。**建议首版 `use_capability` 对 CUA 的每次调用都把审批下沉到设备 ConsentGate，由设备同意结果决定是否执行**；这样只弹一次（服务端不重复弹），且服务端被攻陷也不能绕过设备门。服务端可记录/展示审批事件用于审计，但不能替用户点击。

> 该“设备 ConsentGate 作为 CUA 审批通道”的方案是对现有“服务端一次性审批票据”的扩展，PRD §5.4 目前没有这条通道；实施前应把设备授权语义补入 PRD（本报告不改 docs）。

**授权范围建议：**

| scope | 绑定与生命周期 | 默认 |
| --- | --- | --- |
| `once` | 单次 `tools/call`：绑定 `(tool_call_id/turn_id, tool_name, sha256(canonical arguments))`，TTL 建议 120s，使用即消耗；失败/拒绝也消耗，不能重放 | 默认 |
| `session` | 绑定 `(server base URL, tenant, user, device_id, session_id, project_id, tool_name)`；会话结束（服务端结束/登出/切换设备/服务地址/用户）或达到本地/策略最大 TTL（建议 8h）失效；不跨重启 | 允许，需每次显式选择 |
| `permanent` | 绑定 `(server base URL, tenant, user, device_id, project_id, tool_name)`，DPAPI 持久化；直到用户撤销/策略禁止/设备重置；不因登出消失但只在同一绑定生效 | 可允许但由产品决定；默认不在 UI 首位；建议用户显式二次确认，优先 Windows Hello/系统密码（Hello 未实现时至少不可静默创建） |

- 首次 CUA 使用前需要设备级总开关（`cua.enabled` 默认 false）；开关打开也要每次工具调用按上表授权。授权 UI 显示真实工具名、参数摘要（敏感参数打码）、将作用于哪些应用/窗口的可用信息、会话/项目/服务器来源与期限；**提示必须显示在设备前景窗口**，不可仅依赖远程 Chat UI；如果窗口不在前台，通过托盘/系统通知提醒并等待用户返回，超时拒绝。不能接受服务端通过 WS 传来的“已批准”消息作为同意。
- 拒绝：单次拒绝立即返回 `cua.consent_denied`，不自动弹第二次；可提供“本会话不再询问此工具”的**拒绝规则**（与授权一样持久化、可撤销）。拒绝不能变成“以后默认允许”。
- 撤销：Settings/托盘列出活跃与永久授权，可逐条/全部撤销；撤销立即阻止新调用；正在执行的动作由用户“停止桌面控制”触发取消/杀 cua-driver 子进程（可能已产生部分副作用，必须告知）；服务端会话结束自动清 `session`；服务端撤销用户/设备导致连接关闭。服务端策略收紧立即使相应授权失效（即使本地 still 存着），后端不可把收紧恢复为放宽。
- 授权与服务端策略：服务端 `allowed_scopes/allowed_tools` 只能缩小；`permanent` 若被服务端禁止，设备上可保留记录但“暂停”，直到策略恢复；设备本地 `allow_permanent=false` 永远压过服务端允许。**服务端不能新增授权，不能把 `once` 提升为 `session/permanent`**。
- 记录与确认：授权创建/拒绝/撤销、工具调用开始/结束、参数哈希、scope、服务器/会话/项目、结果分类写本地审计；服务端审批/调用/撤销写服务端审计。CUA 参数本身可能含敏感文本（例如输入密码），现有消息表/assistant tool_calls 持久化语义会存 raw args（PRD §5.4 也明确审批事件保留原始参数）；首版审计只存哈希/长度，不把 raw args 再写日志；UI/文档必须说明“工具参数可能进入会话历史”，敏感场景用 `credential=isolated`（完全禁用 CUA）或不要输入敏感数据。`no_retention` 当前未实现，不能对外宣称。
- 应急停止：执行期间有可见状态（托盘/标题/悬浮提示），用户可随时停止；停止后应取消/杀 cua-driver 进程并拒绝后续调用直到重新授权。Windows 安全桌面（UAC）无法由普通进程注入/读取；不要承诺能自动确认 UAC。

**授权作用域的威胁说明**：`session/permanent` 授权的是“某个工具可以在该 HTTP 服务器/会话/项目下被调用”，服务端若被攻陷仍能在授权范围内调用（这是用户选择永久/会话级授权的固有含义）；它不能突破工具名、项目/设备、credential/network 策略、本地总开关。危险工具（脚本/命令执行、读写任意文件/剪贴板等）应默认不允许 permanent，甚至只允许 `once`；具体工具风险清单随 cua-driver 版本审核。

### 4.6 隔离策略（与 PRD §10 对齐）

- `credential=isolated`：**所有 CUA 工具整批拒绝**（包括截图/读屏幕/只读状态；cua-driver 可读任意应用，包括凭证管理器/浏览器）；`use_capability` 若可能代理到 CUA/未知外部能力，同样拒绝；浏览器工具沿用 PRD 禁用。拒绝发生在工具解析和调用两层，错误码 `isolation_credential_denied`，并审计。
- `network=offline`：旧策略把 `cua-driver_*`、`browser_*` 作为网络风险工具；CUA 可以操作浏览器/终端/任意应用，无法证明不外呼，因此**整批拒绝**。对 cua-driver 的遥测已关闭不等于它能离线，不据此放行。若产品希望离线允许只读 CUA，需单独设计可证明的本地策略，不建议首版放宽。
- 策略解析失败/缺失：按旧 [isolation_policy.py](../python-engine/app/isolation_policy.py) 的 fail-closed 思路拒绝 CUA（不要因读取失败回退 `standard/default`）；`credential=isolated` 时不能通过远程策略/本地授权绕过。
- `network=offline`/`credential=isolated` 下不允许注册/发现 CUA 工具而“只是列表”；设备模型不应看到可用 CUA 能力，调用被拒绝。
- 命令/Git/文件写隔离：不在 CUA 首版解决；设备桥文件写需独立写租约（§3.5）。

### 4.7 超时、错误、离线

- 超时层次：MCP 请求（list）30s、工具调用 55s；设备 HTTP/WS 隧道略长，服务端等待略长于设备执行（如 60s / 62s），避免“上层先断、设备还在执行”。服务端 `cua.list` 约 10s 超时不阻塞整回合；`cua.call` 约 60s；本地设置可收紧但不得超过策略/硬上限。具体数值全部来自 §5 配置/策略，不在代码散落魔法数。
- 设备离线：立即返回 `device_offline`；不排队、不缓存、不 fallback。驱动缺失/版本不符/哈希失败/遥测关闭失败：`cua_unavailable` 类错误，UI 显示修复指引（重装/更新），不以“工具不存在”吞掉。
- 运行中桥断开：正在执行的 CUA 调用结果未知，报 `cua_result_unknown`/`connection_lost`；不自动重试（可能已点击/输入两次）；由用户/Agent 决定是否重新发起。服务端重启/重连不恢复授权请求；未完成审批无效。
- 错误给模型的是可读且脱敏的短消息；给 UI/审计的是稳定 code；不把 Go/Python/JS 异常堆栈或绝对路径返回给模型/服务端。

### 4.8 执行位置矩阵

| 场景 | `use_capability`/CUA 解析 | cua-driver 进程 | 授权 UI |
| --- | --- | --- | --- |
| local 模式，本地项目 | desktop 进程内 CapabilityProvider | 用户桌面（同一机） | 本机前景 GPUI |
| cloud 模式，`provider=client` 项目 | server 维护设备/项目映射 → WS `cua.call` → desktop | **用户桌面**；服务器不启动 | 用户桌面（设备）前景；服务端只显示状态/审计 |
| cloud 模式，非 client 项目（仅聊天） | 无设备 CUA 能力；模型看不到 CUA；若调用则明确拒绝 | 不启动 | 不适用 |
| Web 客户端 | 无本机桌面/设备桥，不暴露 CUA | 不适用 | 不适用 |
| 服务端自己机器（server 项目） | 不属于本功能；不得用 client 项目名义启动服务端 cua-driver | 禁止 | 不适用 |
| 设备离线/未登录/被撤销/隔离策略禁止 | 不注册/不执行，错误返回 | 不启动/终止 | 不弹“允许”，直接说明原因 |

---

## 5. 统一配置模型（生产可调项）

### 5.1 分层、来源与禁止项

| 层 | 内容 | 权威性 |
| --- | --- | --- |
| **L0 编译期默认/硬上限** | 安全上限（超时/大小/页数）、默认值、固定协议常量、更新源与验签公钥、cua-driver 版本/哈希 | 不能被配置放宽；安全底线不可关 |
| **L1 Bootstrap 环境变量** | 仅 `CHIRON_CONFIG_PATH`（配置文件路径）、`CHIRON_DATA_DIR`（数据目录，可选）；测试/CI 可用配置路径或测试注入 | **仅定位**；不能设置模式、URL、策略、超时；不覆盖已保存配置 |
| **L2 设备配置文件** | `config.json`（每 Windows 用户）；连接、设备桥/CUA 本地上限、更新行为、策略缓存路径等（见 §5.2） | 本地最高权威（除 L0 硬上限）；部分需重启，部分热更新 |
| **L3 服务端下发客户端策略** | `GET /v1/client/config` 返回的策略文档（§5.3），缓存于本机并绑定 server | **只能收紧**，不能放宽 L2/L0；只能在认证后获取 |
| **L4 用户运行时授权** | `once/session/permanent` CUA 授权、根目录授权、写授权；DPAPI/ACL 存储，**不是 config** | 用户本地决定；与 L2/L3 取交集；可撤销 |

- **环境变量白名单（新能力）**：`CHIRON_CONFIG_PATH`、`CHIRON_DATA_DIR`；密钥引用类 env（例如现有 Provider 的 `api_key_env` 指向的环境变量名）继续存在，但密钥值不得写入 config/日志；新增环境变量默认应为 0 个。现有 `CHIRON_API_BASE_URL`、`CHIRON_API_URL`、`CHIRON_GATEWAY_*`、`CHIRON_CUA_DRIVER_BIN`、`CHIRON_DESKTOP_MODE` 不是新生产可调项：应制定迁移/废弃表，将其值导入配置文件后不再读取；迁移期至少保证不以 env 覆盖已保存的安全项。`CHIRON_CUA_DRIVER_BIN` 生产禁用（见 §4.1）。
- **禁止**新增“只能靠环境变量”的配置：所有新键必须出现在 §5.2/§5.3 的类型化 schema，由 `chiron-config`（建议新 crate，当前不存在）统一解析、校验、提供来源与热更新通知。服务端也使用同一模型（服务端配置优先用文件/管理接口；仅 bootstrap/密钥引用用 env）。

### 5.2 设备配置键（`config.json`，建议 schema v2）

```json
{
  "config_version": 2,
  "connection": {
    "mode": "local",
    "api_url": "",
    "allow_insecure": false,
    "connect_timeout_secs": 10,
    "request_timeout_secs": 30,
    "tls": { "mode": "system", "spki_sha256": [] }
  },
  "device_bridge": {
    "enabled": true,
    "heartbeat_secs": 30,
    "read_timeout_secs": 90,
    "op_timeout_secs": 15,
    "write_timeout_secs": 10,
    "ticket_request_timeout_secs": 10,
    "reconnect_initial_ms": 3000,
    "reconnect_max_ms": 30000,
    "max_message_bytes": 1048576,
    "fs": {
      "allow_write": false,
      "max_read_bytes": 8388608,
      "max_write_bytes": 8388608,
      "max_list_entries": 500,
      "max_walk_files": 5000
    }
  },
  "cua": {
    "enabled": false,
    "idle_shutdown_secs": 300,
    "startup_timeout_secs": 10,
    "request_timeout_secs": 30,
    "tool_timeout_secs": 55,
    "telemetry_disable_timeout_secs": 5,
    "authorization": {
      "default_scope": "once",
      "allow_session": true,
      "allow_permanent": true,
      "once_ttl_secs": 120,
      "session_ttl_secs": 28800,
      "approval_timeout_secs": 60
    }
  },
  "remote_policy": { "refresh_secs": 300, "stale_after_secs": 86400 },
  "update": {
    "enabled": true,
    "channel": "stable",
    "check_interval_secs": 86400,
    "auto_download": false
  }
}
```

约束与说明：
- `config_version` 不是数据库 schema；未知未来版本不读取、不降级；由新应用显式迁移。设备 token/私钥/授权绝不进此文件。`cua.driver` 路径/版本/哈希/更新 URL 不是配置项（固定构件与嵌入公钥），仅必需的运行时数值可配置。
- `connection.mode` 只接受 `local|cloud`；`api_url` 绝对 URL，仅 `http/https`，禁止 userinfo/query/fragment，path 可作为 base（WS/票证/策略端点都从同一 base 派生，不能只替换 path 丢掉子路径）。`https` 必须验证证书；`http` 只允许回环或显式 `allow_insecure=true`。loopback：`127.0.0.0/8`、`::1`、`localhost` 等，按 literal/规范化判定；不要信任由任意 DNS 解析出的“本地”域名。`allow_insecure` 不与旧 URL 复用：URL 变更后该项重置/需要重新确认；更新端点不受它影响。
- TLS：`mode=system` 用 OS 信任库；`mode=pinned` 需非空 32 字节 SHA-256 SPKI 固定串（base64 或 hex，schema 固定一种），仍执行主机名/证书校验，pin 失败即拒绝，不 fallback 到系统信任。无“跳过证书验证”模式。现有 reqwest 客户端已禁重定向/代理；新增 pin 需要自定义 rustls verifier，属于独立实现与测试项。
- CUA 总开关默认 false；`allow_permanent=true` 只是允许用户选择，不代表自动授予。`credential=isolated`/`network=offline` 的拒绝是硬编码安全策略，不提供本地/远程开关放宽。
- `device_bridge.enabled` 只控制 cloud 连接；local 模式本来就不启动桥客户端。`allow_write` 是本地天花板，实际写还需服务端写租约和本地写授权。

### 5.3 服务端下发的客户端策略（`GET /v1/client/config`，建议）

```json
{
  "policy_version": 1,
  "revision": "7",
  "issued_at_ms": 1780000000000,
  "cua": {
    "enabled": true,
    "allowed_tools": ["*"],
    "denied_tools": [],
    "allowed_scopes": ["once", "session"],
    "session_grant_max_ttl_secs": 3600,
    "tool_timeout_max_secs": 45,
    "approval_timeout_max_secs": 60
  },
  "device_bridge": {
    "enabled": true,
    "op_timeout_max_secs": 15,
    "writes_enabled": false,
    "max_read_bytes": 8388608,
    "max_write_bytes": 8388608
  },
  "compat": {
    "min_client_version": "V2.270101.1",
    "min_server_version": "V2.270101.1"
  }
}
```

- 服务端存于数据库/配置文件（Rust `settings` 表或新表；当前没有 `/v1/client/config`、没有管理接口、没有对应持久化 schema 的现行实现）。`revision` 变化驱动客户端刷新/失效；客户端缓存到数据目录（不含秘密，但需 ACL），绑定完整 base URL。未登录不请求；登录成功、启动、重连、定时刷新时获取；切换 server/用户清空。
- 策略是**限制**：`allowed_tools` 为空/缺省按保守解释，`denied_tools` 永远优先；未知 policy_version/字段类型/损坏文档 → `client_policy_invalid`（CUA 与写关闭）；不认识的未来字段忽略而非放大权限。
- `policy_revision` 在设备桥 hello 中可与服务端一致，用于工具清单缓存失效；变更后新的 CUA 调用按新策略，不追溯已完成调用。服务端无 `/v1/meta` 声明 `client_config` 时不开放设备桥（v2 必需的兼容门）。
- 配置管理：服务端管理接口（管理端）要求 browser/管理员写权限并审计；若使用现有 `admin:write`，须在团队生产前按 PRD §10 收窄/审阅权限（当前已有此类缺口，不在本报告假装解决）。

### 5.4 默认值一览（与 §5.2 对应）

| 键 | 默认 | 边界/说明 |
| --- | --- | --- |
| `connection.mode` | `local` | 首启仍应让用户明确选择，不静默固化 |
| `connection.api_url` | `""` | 非空时才允许 cloud；仅 https（回环或显式允许除外） |
| `connection.allow_insecure` | `false` | 仅对当前 URL 生效，需显式确认 |
| `connection.connect_timeout_secs` / `request_timeout_secs` | `10` / `30` | 硬上限来自 L0；长期 SSE 不受普通请求超时截断 |
| `connection.tls.mode` / `spki_sha256` | `system` / 空 | pinned 时非空；仅重启生效 |
| `device_bridge.*` | 见 §5.2（30/90/15/10/3000/30000/1048576） | 服务器可下发更小上限；不允许无界重连/无限消息 |
| `device_bridge.fs.allow_write` | `false` | 本地天花板；写租约不得覆盖它 |
| `cua.enabled` | `false` | 用户显式 opt-in；与 policy.enabled 取 AND |
| `cua.idle_shutdown_secs` | `300` | 0 表示不主动回收需另定义；建议不允许 |
| `cua.*_timeout_secs` | 10/30/55/5 | 设备侧可先于服务端超时，给出可读错误 |
| `cua.authorization.default_scope` | `once` | 仅 `once|session|permanent`；策略可缩小 |
| `allow_session` / `allow_permanent` | `true` / `true` | 本地是否允许用户选择该范围；默认授权仍是 once，不自动授予 |
| `once_ttl_secs` / `session_ttl_secs` | `120` / `28800` | 策略可缩小；过期即拒绝 |
| `approval_timeout_secs` | `60` | 超时=拒绝 |
| `remote_policy.refresh_secs` / `stale_after_secs` | `300` / `86400` | 超 stale 按 §5.7 失败关闭 |
| `update.enabled` / `channel` / `check_interval_secs` / `auto_download` | `true` / `stable` / `86400` / `false` | 更新源/验签不可配置；`auto_download` 也不自动重装 |

### 5.5 合并/优先级规则

- 连接类：`effective = L2`（受 L0 校验），L1 仅决定读取路径，L3/L4 不参与。L2 缺失字段用 L0 默认；**非法/未知的安全字段不静默用默认**（见 §5.8）。
- CUA/设备能力类：`effective = L0 交集 L2 交集 L3 交集 L4`。具体：
  - 布尔开关：`enabled = local.enabled && policy.enabled`（策略缺席则按不可用/需刷新，见下）；`credential=isolated`/`network=offline` 是比上述更优先的硬拒绝。
  - 工具集合：`policy.allowed_tools ∩ (不允许列表补集)`，`denied_tools` 永远胜出；未在 cua-driver 固定工具清单内的本地名拒绝。
  - scope 集合：`policy.allowed_scopes ∩ local.allowed_scopes`；`permanent` 需要两者都允许且用户明确选择。
  - 超时/字节上限：取较小值（stricter）；`heartbeat` 允许服务器要求更频繁，但不得低于 L0 安全下限（防止服务端把客户端拖入重连/心跳风暴）；重连退避客户端本地配置优先，服务端不能把它调得过小。
  - 已存在授权：每次调用按“当前有效策略”重新判定；策略收紧会使超出新范围的授权暂停/失效（不删除用户记录，以便审计，但不得执行）。
- 来源追踪：每个有效值带 provenance（default/file/policy/grant）用于 Settings 显示和排障；不要把策略原文/authorization header 写日志。

### 5.6 启动 vs 热更新

| 配置 | 生效时机 | 备注 |
| --- | --- | --- |
| `connection.mode`、`api_url`、`allow_insecure`、`tls.mode/spki_sha256` | **重启**；保存后明确提示 | 运行中不热切后端；切换前停桥/停 CUA；重启后才打开对应栈 |
| `connect_timeout_secs`、`request_timeout_secs` | 热更新，新请求生效 | 进行中的 SSE 不中断；重连时用新值 |
| `device_bridge.enabled`、心跳/读超时/重连/上限 | 热更新；`enabled=false` 立即停止连接；心跳参数在下一次连接/negotiation 生效 | 在途请求不改变 deadline；关闭时不发送新请求；本地授权保留 |
| `device_bridge.fs.allow_write`、大小上限 | 热更新；新 op 生效；关闭写入立即拒绝 | 与服务端写租约取 AND |
| `cua.enabled` | 热更新；关闭立即拒绝新调用并终止 cua-driver（或等当前调用按取消处理） | 进程重启后仍为 false 除非保存为 true |
| `cua.*timeout*`、`idle_shutdown_secs` | 热更新，新调用/新进程生效 | 正在执行的工具调用不被静默延长 |
| `cua.authorization.*` | 热更新，新审批/新调用生效 | 缩小范围使超范围授权暂停；不追溯已完成调用 |
| `remote_policy.refresh_secs/stale_after_secs` | 热更新 | 新节奏从下个定时器生效 |
| `policy`（服务端下发） | 启动/登录/定时刷新/重连时拉取，热更新 | 策略 revision 变化立即作用于新调用/工具清单；不做常规整机重启 |
| `update.*` | 热更新更新定时器 | `auto_download` 只下载不静默安装；安装/重启由用户确认 |

文件监听可选：监听自身 config 的原子替换，校验成功后应用可热项；校验失败保持上一份有效配置并显示错误，不切换安全字段。不要把“监听到临时文件半写入”当作生效。

### 5.7 失败语义与离线策略

- 启动时配置解析/校验失败：旧文件不覆盖，备份当前损坏文件（保留排查），停在恢复/连接设置；不自动选择 local/cloud。`config_version` 未来版本 → 不支持界面，不降级。
- 运行中热更新失败：保留最后已知有效设置，审计/提示；不要部分应用一个不一致的配置。
- 服务端策略获取失败：若本机无缓存或已超过 `stale_after_secs` → CUA 不可用、设备文件写禁用；只读文件操作仍须通过本地根授权（可按本地默认继续），因为其边界不依赖服务端策略。如果有新鲜缓存，继续按缓存到过期，同时显示离线/重试状态。策略失效时 CUA/写请求在设备桥处理前拒绝，不把请求排队等策略恢复。
- 设备桥网络失败：重连退避；本地正在授权的提示超时拒绝；不把“服务端暂时不可达”当作授权通过。
- CUA 相关硬失败：驱动缺失/版本不符/哈希不符/遥测取消失败/授权超时/隔离策略拒绝 → 不可用/拒绝，错误可操作，不静默重试无限次。
- 更新失败（下载/验签/版本不符/签名错误）：保留当前版本，不静默降低安全设置，不重试到 UI 卡死；提示手动重试。更新安装前必须停 CUA/设备桥并告知正在运行的工作会被中断。

### 5.8 迁移与旧键

- 迁移只读：旧 Electron `config.json`（`mode/apiUrl/allowInsecure`）、当前 Rust `config.json`（`api_base_url/request_timeout_secs`）先备份；输出 schema v2 的**建议值**；`mode=cloud` 不自动启用（旧 cloud 已废除）；`allowInsecure=true` 不自动继承为有效 `true`（重新确认）；`apiUrl` 作为预填值，用户确认后才成为 `connection.api_url`。`api_base_url` 在当前 Rust 桌面实际上未用于构造客户端（见 [desktop/main.rs](../rust/crates/chiron-desktop/src/main.rs) 与 [desktop/config.rs](../rust/crates/chiron-desktop/src/config.rs)），因此也不能直接视为 cloud 配置。
- 旧设置 `ui.theme/language` 与用户偏好分离，不在本 schema 强行合并；用户偏好继续按现有 `user_preferences` 语义。
- 环境变量/旧脚本的迁移：现有 `CHIRON_API_BASE_URL`、`CHIRON_GATEWAY_*`、`CHIRON_CUA_DRIVER_BIN` 等逐步改为配置文件/管理接口；在迁移完成前，若仍读取，只能作为明确的 bootstrap/兼容层并记录废弃，不能成为新功能的唯一配置入口。服务端网关现有 20+ 个路径/超时 env（[gateway/config.rs](../rust/crates/chiron-gateway/src/config.rs)）应同批收敛，避免桌面已统一而服务端仍散落。

### 5.9 证书、更新与 GitHub Release 关联

- **连接证书**：上述 `connection.tls`；只用于 API/WS 端点，不能用于关闭校验。API URL 是 base，WS/票证/策略端点同源派生；更改 URL 清 token/授权。当前客户端 `no_proxy()`，首版不继承系统/环境代理；企业代理若必需，需单独设计受控配置，不能通过 env 偷加。
- **更新源**：按用户决定，仅 GitHub Release。**更新源、仓库、资产命名模板、验签公钥/证书指纹、最低版本策略的验签根是编译期固定值，不放入 config、不从 env 读、不由服务端下发**。`update.channel` 只选择官方 release 通道（首版固定 `stable`），`check_interval_secs`/`auto_download` 是行为；不存在 `update.url`/`update.repo` 配置。
- **自签名**：安装包/可执行文件的 Authenticode 自签名证书只用于标识与可选的本机信任；更新完整性以**嵌入公钥验证 release 签名/清单 + 每个资产 SHA-256**为准，不能依赖系统信任自签名证书。自签名证书到期/轮换与验签公钥轮换应带 `next` key 双签流程；绝不能从配置文件取公钥。验签失败/回滚版本/非官方 release → 拒绝，不存在“跳过验签”。
- **更新与应用数据**：更新不可更换 appId/数据目录（否则 token/设备身份丢失，需重新配对）；安装前保留 config/DPAPI/授权；安装后首次启动做配置迁移与 schema 校验。更新 cua-driver 随应用版本一起，不接受只更新驱动而不更新应用（反之亦然）。更新必须在 CUA/写操作空闲时进行；不能静默重启。
- **版本**：用户示例 `V2.270101.1` 作为产品版本/Release tag；Windows 文件版本资源需满足其数字格式约束，构建系统要明确映射；比较用解析后的数值分段，不用字符串排序。服务端能力握手中的 `min_client_version` 阻止过旧客户端继续用不兼容的远程功能，但更新仍只从 GitHub Release 获取（不能把“升级”变成服务端下发文件）。发布前须在真实 GitHub Release 演练验签/下载/安装（见 §8）。

---

## 6. 安全威胁模型与失败关闭（对应 PRD §10）

| 威胁 | 设计控制 | 失败关闭行为 | 对应验收 |
| --- | --- | --- | --- |
| 服务端/模型让服务端自己执行 CUA | 设备能力仅通过 `provider=client` + 设备上下文解析；服务端不 spawn、不 fallback；Web 无设备能力 | 设备离线/非 client → 明确拒绝 | 双端 + 真机拒绝 |
| 被攻陷的服务端伪造用户同意 | 授权只能由设备本地前景 UI/ConsentGate 创建；WS/远程 UI 不能授予；永久授权需显式确认；策略只能收紧 | 缺有效授权 → 拒绝；超时 → 拒绝 | 授权状态机/恶意服务器 stub |
| 服务端指定任意根路径 / 目录穿越 / symlink/junction | 本地 root_id 授权表；canonicalize/realpath；不词法回退；拒绝 UNC/系统目录；请求只带 root_id + 相对路径 | 不在已批准根 → 拒绝 | Windows 真机路径测试 |
| 设备身份盗用/重放/跨服务器重放 | Ed25519 + DPAPI；证明含 audience/issued_at/nonce；TOFU 绑定 key_id；票证一次性 ≤60s 只存哈希；WS Header 鉴权；token 撤销关闭连接 | 绑定不符/过期/重放 → 401/403；已撤销 → 停止重连 | 身份/票证/WS 集成 |
| token 泄露（URL、日志、跨 origin、磁盘） | Bearer 仅 Header；不登录 URL/query；DPAPI 用户范围、绑定完整 base URL；不落 config/日志；401 清除；无重定向/环境代理 | 跨 origin 不复用；无 token 不连；401 回登录 | DPAPI/日志扫描/URL 测试 |
| 明文降级/证书错误 | HTTPS 默认强制；非回环 HTTP 需显式 `allow_insecure`（仅当前 URL）；不提供跳过 TLS 校验；TLS pin 可选但强制主机名校验；WS 同源派生 | 校验失败拒绝；不自动换 http/忽略证书 | 配置/连接测试 |
| 供应链/驱动替换/遥测外泄 | cua-driver 固定版本+内置哈希+仅安装目录；启动前 telemetry disable；不接受路径/版本由服务端/env 下发；工具清单审核；无自动旁路更新 | 哈希/版本/遥测关闭失败 → CUA 不可用；未知工具 → 拒绝 | 打包/启动/篡改测试 |
| 屏幕/键鼠造成凭证泄露 | `credential=isolated` 整批 CUA 拒绝；`network=offline` 整批拒绝；所有 CUA 都需设备授权；锁屏/安全桌面拒绝；可见状态/停止 | 隔离策略/锁屏/未授权 → 拒绝 | 隔离/真机锁屏测试 |
| 模型误操作/提示注入 | 设备本地 scope 限制、一次性授权可绑参数哈希、工具白名单、永久范围谨慎、工具参数可能敏感需明确告知；危险工具默认严格 | 超范围/过期/拒绝 → 不执行；错误回模型 | CUA 授权/审计 |
| 服务端多租户隔离失效 | 票证/Hub/policy 按 tenant+user+device；查询跨租户 404；WS 只向匹配用户转发；管理员操作审计 | 越权 404/403；不泄漏存在性 | 多租户/WS 集成 |
| 设备桥长连接假死/风暴/替换串包 | 服务端心跳/Pong、读超时、请求 id 单连接、替换旧连接时在途失败、退避+抖动、单设备 CUA 串行 | 超时/断线 → 在途失败，不重放写/CUA | 心跳/重连/替换测试 |
| 反向代理/回环免口令被远程利用 | 远程 profile 强制 `local_bootstrap=false`；不能只信 loopback 来源判断；远程服务端测试 | 远程本地引导请求拒绝；不签发 token | 代理来源测试 |
| 更新被替换/降级 | 仅 GitHub Release；嵌入验签公钥与 SHA-256；拒绝降级；没有 update.url/config 公钥；自签名可信链独立 | 验签/哈希/版本失败 → 不安装、保留旧版 | 更新验签/篡改/降级测试 |
| 配置被篡改/损坏 | L0 硬上限、L2 校验、L3 只能收紧、L4 本地；损坏进恢复、不静默默认 | 未知字段/版本/非法组合 → 不启动/禁用能力 | 配置测试 |

**需要特别写进产品/安全说明的边界**：DPAPI 不防同用户恶意软件；`cua-driver` 是用户态、可操作任意应用（包括凭证管理器），因此 `credential=isolated` 下整批禁用；`network=offline` 下整批禁用；自签名不会被 Windows 默认识别成受信发行者，用户仍可能看到 SmartScreen/UAC；UAC 安全桌面不能自动确认；CUA 工具参数会进入对话历史（当前消息存储语义），敏感输入不要用 CUA 或在隔离策略下禁用；`no_retention` 与完整 KMS/团队 RBAC 仍未实现（PRD §10 已知缺口）。

---

## 7. 分阶段实施里程碑（可独立验收的最小切片）

> 下列均**尚未开始**；工作量为粗估人日，不含联调等待、真机验收与发包，假设 2–3 名 Rust 工程师；服务端工作与客户端并行但需独立批准。所有切片先写测试/stub，再接真机/真实服务。

| 切片 | 交付 | 独立验收 | 依赖 | 粗估 |
| --- | --- | --- | --- | --- |
| **S0 契约与配置地基** | 统一 `chiron-config`/类型化 schema v2（设备 + 服务端策略 + 来源/precedence + 热更新通知）；`/v1/meta`、`/v1/client/config` 类型与测试向量；设备 v2 证明/票证/WS 帧/错误码的契约文档/类型；旧 config 只读迁移器与备份规则 | 单测：合并/交集/策略只能收紧、非法配置不启动、旧配置预填不自动 cloud、热更新表；无需网络/UI | 用户确认远程服务端路径；无 | 3–5 |
| **S1 云端启动与登录（客户端）** | 顶层 local/cloud 分支（cloud 不打开 store/不启 gateway/agent/MCP）；`CredentialStore`（DPAPI token + base URL 绑定 + 登出/401）；`ConnectionSetup` 与 Login cloud 分支；`/v1/meta` 兼容门；错误分类；本地 stub | 桌面集成测试（stub）：cloud 启动不创建 SQLite；登录/重启 token 恢复；URL 变清 token；TLS/明文规则；离线/401/版本不兼容状态；未授权不发 token | S0、服务端 stub；不依赖 S2 | 5–8 |
| **S2 设备身份、票证与 WS v2** | `chiron-device` 协议/证明/票证/Hub/客户端；DPAPI 设备密钥与 ID；`POST /v1/device-fs/ticket` + WS v2（服务端与客户端）；hello/ready、心跳、撤销、替换、单连接回包 | 单测：证明/票据/绑定/时钟/哈希；集成（stub Gateway）：一次性、过期、重放、撤销、token 撤销、心跳超时、断线在途失败、连接替换、消息上限；无 CUA/无文件也可独立完成 | S0；S1 可并行 | 7–11 |
| **S3 设备文件只读与根授权** | 本地 root 选择/`root_id` 授权表；`fs.list/stat/read/hash/walk`；canonicalize/拒逃逸/拒 UNC/系统目录；消息分块/大小限制；设备状态/撤销 UI | Windows 真机路径测试（symlink/junction/UNC/敏感目录）、只读上限、离线/撤销；服务端 stub 的 root_id 流程；审计脱敏 | S2 | 4–7 |
| **S4 CUA 本地闭环** | `chiron-cua` MCP stdio 客户端；固定 0.73.7 清单/哈希；`telemetry disable`；进程树/超时/重启限制；`use_capability` 固定 schema；engine 能力层；本地 ConsentGate 与 once/session/permanent 授权/撤销；credential/network 隔离；审计；Settings CUA 区块 | 假 MCP 进程单测（>64KiB 行、分页、超时、崩溃、遥测失败、未知工具）；本地桌面 + 真实 cua-driver 仅做受控动作（需用户批准）；拒绝/隔离/撤销/永久授权状态机；无服务端可完成本地 CUA | S0（engine 能力层）；可与 S2/S3 并行；真机依赖用户授权 | 7–11 |
| **S5 远程 CUA 经设备桥** | 服务端项目/设备上下文（最小）；engine 解析 client 项目的 CUA 能力；WS `cua.list/call/consent`；设备 ConsentGate 在远端请求中的 UI；工具清单缓存/失效；服务端策略版本 | 双端 stub：server 请求→desktop 授权→cua 假进程→结果；设备离线/未授权/隔离/策略收紧/重连不重放；服务端绝不落本地；审计 | S1–S4 + 服务端项目/策略（Srv） | 7–11 |
| **S6 写回、设备管理与策略刷新** | 服务端项目写租约 + 设备本地写授权；`fs.write` 原子写/expected_hash/mkdir/rename/remove 受控范围；`/v1/devices` 列表/撤销；`/v1/client/config` 缓存/刷新/失效；设备桥状态 UI；撤销 UI | 双门缺一即拒；路径/并发/原子性；设备撤销断连与状态；策略收紧立即禁用新调用、stale 关闭 CUA/写；跨用户/跨租户 404 | S3/S5；服务端设备/策略持久化 | 5–9 |
| **S7 更新/打包/真实发布** | 固定 GitHub Release 更新源、嵌入验签公钥、自签名安装器、cua-driver 资产打包/哈希/许可、版本 `V2.270101.1` 映射、配置升级、更新前停桥/停 CUA | 打包内容/EXE 哈希/第三方许可；隔离网络验签与篡改/降级拒装；真机安装/升级/卸载/回滚；GitHub Release 真实演练；自动更新不静默重启 | S1/S4、发布流水线、真实证书/仓库；用户密钥 | 5–9 |
| **Srv-A 远程服务端最小可用** | 远程 profile（强制 local_bootstrap=false、TLS/反代、账号/限流/审计）、`/v1/meta`、会话/回合/SSE + `client/config` 持久化与权限；SQLite 仅作单实例试点或 PostgreSQL 团队实现 | 远程 login/session/turn/SSE；代理来源不能本地引导；策略管理 RBAC/审计；跨租户 404；真实服务端集成 | 服务端独立里程碑；当前不存在 | 8–12 |
| **Srv-B 设备/项目/CUA Hub** | 设备绑定持久化、票证/WS v2 Hub（单实例）、设备列表/撤销、项目 `provider=client`/root_id 映射、服务端向设备发起 fs/CUA 调用、引擎 capability provider、审计/策略 | 双端真实（Windows 客户端 + 服务端）完整链路；多租户隔离、撤销、重连、审计；服务端无本地 fallback | Srv-A + S2–S5 契约 | 8–12 |
| **Srv-L 旧栈兼容探针（仅 A 被选时）** | 旧 Go 服务端登录/会话/回合/SSE 契约探针；v1 票证/WS/CUA 适配器；已知限制清单 | 旧服务端 spike 记录；真实旧服务端 CUA 链路；不可用即停止，不静默混跑 | 用户选择 A | 3–8 + 适配 |

**依赖顺序/关键路径**：`服务端来源确认 → S0 契约配置 → (S1/S2 并行) → S3 文件 & S4 CUA（并行） → S5 远程 CUA → S6 写回/管理/策略 → S7 发布`；服务端 Srv-A 必须先于任何真实 cloud 对外发布，Srv-B 先于 S5 真实联调。**先做**：(1) 服务端来源与最小契约（含 `/v1/meta`、`/v1/client/config`、v2 票证/WS）；(2) 设备身份 DPAPI + 一次性票证 + WS v2 客户端/网关骨架；(3) 统一配置 + cloud 启动/登录/无本地栈 + DPAPI token（并用 stub 验证）。CUA 本地 MCP 可并行第四条。

**一轮内不能完成**：以上合计粗估约 40–60 人日客户端 + 16–24 人日服务端（仅到可联调/真机验收前，不含团队完整后端、PostgreSQL 迁移、真实发包/证书/GitHub 运营、浏览器宿主与旧栈退役），远非一轮可交付。**本轮仅新增本报告，无代码、无测试、无构建。**

---

## 8. 验收测试清单

> 标记【真机/授权】的项目需要 Windows 真实桌面、cua-driver 实际操作、证书/签名或用户授权/真实账号；CI 单测与本地 stub 不能替代。所有测试在实现后执行，本报告不声称已执行。

### 8.1 配置与云端

- [ ] 单测：`config_version` 校验；损坏/未知版本/未知安全字段进入恢复而非静默默认；旧 config 只读迁移不自动启用 cloud、不自动继承 `allowInsecure=true`/旧库。
- [ ] 单测：优先级/交集；策略只能收紧不能放宽；策略损坏/缺失/stale 的行为；`revision` 变化使工具清单失效；本地硬上限不可被 file/policy 突破。
- [ ] 单测：环境变量白名单；新键不从 env 读取；`CHIRON_CUA_DRIVER_BIN` 生产不生效；日志/错误/配置扫描无 token/私钥/API key。
- [ ] 桌面集成（stub）：cloud 模式不打开 SQLite、不启动内嵌 gateway/agent/provider/MCP；local 模式只回环；模式切换需重启且不会同时运行两个后端。
- [ ] 桌面集成（stub）：登录成功/失败/429；token DPAPI 重启恢复；401 回登录并清 token；登出停桥并清 session 授权；切换 base URL/不同 path 同 origin 不复用 token；保留 permanent 但 scope 不匹配；无 local bootstrap 按钮。
- [ ] 桌面集成（stub）：服务器不可达/超时/TLS 错误/能力不兼容的分类；无静默本地回退；SSE/读超时不等同会话超时。
- [ ] 服务端：远程 profile 强制关闭 local bootstrap（包括经反向代理的请求）；未认证不可 get client config；设备/策略/审计 RBAC；跨租户 404/404 不泄露。

### 8.2 设备桥

- [ ] 单测：Ed25519 v2 证明（字段/版本/audience/时间窗/nonce/签名）；key_id 计算；DPAPI 加密落盘/错误密钥/损坏；设备 ID 持久化；首次绑定/后续 key 变化拒绝/跨租户拒绝。
- [ ] 集成：票证一次性、过期、重放、并发消费（单赢）、哈希存储；token 撤销后既有 WS 被关闭；无效/过期/已用错误不泄露细节；审计事件不含票据。
- [ ] 集成：WS 握手仅 Header 票据 + 子协议；拒绝 `?token=`/v2 `?ticket=`；v1 只有显式 legacy 适配器；握手后票据即失效；单设备单连接替换，旧连接在途失败且不会串包；事件/回包只在当前连接；消息/请求 id 限制。
- [ ] 集成：心跳/Pong/分块读超时；慢大 op 不被误判离线；断线在途不重放；退避+jitter；401/403/撤销停止重连；协议不兼容停止；睡眠/恢复重连。
- [ ] 【真机】DPAPI 在目标 Windows 用户/另一 Windows 用户下行为；ACL/数据目录；杀进程后无 UIA/驱动孤儿；锁屏/恢复；无管理员权限运行。
- [ ] 文件：root 授权选择/撤销/绑定 server；`root_id` 不泄露路径；路径穿越、`..`、绝对路径、symlink/junction、UNC、`\\?\`、ADS、大小写、长路径、敏感系统目录；读/列表/walk 上限；权限错误不越权。写回测试在 S6 另列。
- [ ] 文件写（S6）：写租约+本地授权缺一即拒；`expected_hash` 冲突；原子替换；删除/rename 需批准；断线/未知结果不重放；审计只含哈希/相对路径。
- [ ] 服务端 stub 与真实服务端：`provider=client` 项目才有设备能力；非 client/其他用户的请求拒绝；项目/设备/租户隔离；服务端离线/设备不匹配不本地回落。

### 8.3 CUA

- [ ] MCP/假进程单测：换行 JSON-RPC；>64KiB 行、8MiB 上限；分页与最大页数；超时/取消/崩溃/子进程写失败；并发 id 匹配；非对象结果/未知 method/畸形 JSON 拒绝；server→client 请求回 -32601；stderr 限长/脱敏。
- [ ] 单测：版本/哈希/路径只能解析内置位置；篡改/缺件/未知工具/重复名拒绝；`telemetry disable` 先于 MCP；取消失败/超时拒绝启动；子进程 env 不含服务端密钥；启动/空闲回收/退出进程树。
- [ ] 工具披露：`use_capability` schema 固定（无 required、无动态工具字段）；无参列表与带参调用；内置工具不能经代理；跨项目/设备/会话/策略禁用；设备离线无清单、不沿用旧设备；工具清单在策略/revision/进程变化后刷新；模型看不到原始 CUA 工具。
- [ ] 授权状态机：默认无授权；once 只执行一次且参数哈希绑定；session 在会话结束/登出/服务器/用户/项目切换后失效；permanent 经 DPAPI 保存/重启恢复/仅绑定范围生效；拒绝只拒当前请求；拒绝规则/永久授权撤销立即生效；审批超时拒绝；服务端不能授予/提升；策略收紧使超范围授权不可用；scope 被策略/本地禁用时不能选。
- [ ] 隔离：【关键】`credential=isolated` 下 CUA 的 list/call/未知外部能力全部拒绝（含只读）；`network=offline` 同样；策略读取失败 fail-closed；`use_capability` 不走旁路；同一测试覆盖 local/cloud 两路径。
- [ ] 【真机/授权】本地模式：打开记事本/受控测试应用、截图/点击/输入（仅测试数据）、停止按钮、拒绝不执行、撤销后不再执行、无 UAC 绕过、锁屏/安全桌面拒绝、空闲回收、中文输入法/DPI/多屏的已知限制记录。
- [ ] 【真机/授权】云端模式：server 会话→设备授权→执行→结果回传；拒绝对端本地回落；服务端断线/TLS 错误/设备离线/重连的未知结果语义；可选授权同步（若实现）审计一致。
- [ ] 脱敏/审计：工具调用事件不写 raw args/屏幕内容；参数哈希；本地审计可列出授权/拒绝/撤销/调用；轮转/权限；服务端审计含操作者/设备/项目/策略版本但不含敏感原文。
- [ ] 许可/供应链：安装包包含指定五件文件与许可；不含 AGPL/perception、DLL/Node/schemas；`THIRD_PARTY_NOTICES`/licenses 更新；cargo-deny/cargo-audit 对新依赖通过；cua-driver 版本自检与嵌入清单一致。

### 8.4 失败关闭与安全

- [ ] 恶意/错误服务端 stub：伪造批准/策略放宽/任意根/CUA 本地 fallback/错误 audience/旧票据重放全部被设备拒绝；服务端不能读取本地未授权根。
- [ ] 网络/证书：错误证书、过期证书、错误主机名、TLS pin 不匹配均拒绝；明文非回环未勾选不发送 token；`allow_insecure` 不作用于 https 证书校验；更新端点不因该开关变明文。
- [ ] 日志/崩溃：超长错误、异常栈/路径/图片内容不进入模型或服务端；token/私钥不出现；审计写入失败是否有界（按现有存储 fail-closed 语义）。
- [ ] 并发/资源：多设备只影响各自；同设备 CUA 串行；大量待审批/超时不会无限增长；重连抖动；服务器多副本不在首版范围（明确记录 501/拒绝，而不是错路由）。

### 8.5 更新与打包（S7，需真实环境/密钥）

- [ ] 【真机】安装/覆盖升级/卸载：配置、token（DPAPI）、设备身份、授权保留；cua-driver 随应用版本更新；更新前停 CUA/桥，进行中的工作有提示；不自动静默重启。
- [ ] 【真机/用户密钥】自签名安装器与可执行文件签名策略；SmartScreen/UAC 实测与用户说明；嵌入验签公钥、SHA-256、release 清单；仅 GitHub Release，无 `update.url` 覆写；错误签名/哈希、降级/未来版本、断网/中途取消均保留旧版。
- [ ] 真实 GitHub Release 演练（非 stub）：tag/资产命名、`V2.270101.1` 与 Windows 文件版本映射、下载/验签/安装；cua-driver 版本清单与许可。
- [ ] 包体与性能复测：安装包/首帧/常驻内存/进程数（含 cua-driver 懒启动与回收）；对照 PRD ≤40MB、空载单进程目标，记录偏差并决定是否重定基线。
- [ ] 旧栈边界：新安装不导入旧库/旧 token/旧设备密钥；B2–B6 不因本报告缩减门禁；旧 Electron / Go / Python 代码与 CI 仍在，不在本轮删除。

### 8.6 需要用户授权/真机/外部环境的事项（汇总）

- 真实 cua-driver 的桌面操作测试（需用户在场同意每一次或被明确允许的会话级测试窗口）；UAC/安全桌面/锁屏/管理员权限场景。
- Windows 真机 DPAPI/ACL、中文 IME/DPI/多屏、安装/卸载/升级、自签名证书信任与 SmartScreen。
- 真实 GitHub Release/签名密钥/仓库操作（用户持有密钥）；真实远程服务端部署、TLS 证书、账号/RBAC/PostgreSQL、反向代理环境。
- 真实旧 Go 服务端作为替代后端时的契约探针（若用户选择 A）；任何生产数据/账号相关操作。

---

## 9. 需要用户补充决定的事项

| 编号 | 问题 | 建议/影响 |
| --- | --- | --- |
| **D-R1（阻塞）** | 首版远程模式连哪种服务端：A 旧 Go/Python、B 新 Rust `chiron-server`、C 其他？ | **建议 B 并作为独立服务端里程碑**；若 A，先做兼容 spike 并接受 v1 限制；C 不建议生产。未定前 cloud 入口不得宣称可用 |
| **D-R2（阻塞）** | 是否批准同步建设远程服务端（至少 Srv-A/B）？只发 Windows 桌面不等于只做客户端 | 不批准则只能推出“本地+CUA”首版，cloud 入口应隐藏/标未实现，不能发布半可用远程功能 |
| **D-R3** | 首版远程项目范围是否接受：文件只读 + CUA（含浏览器经 CUA），文件写回/独立 DOM 浏览器后置？ | 接受可缩短首版；否则必须同时增加写租约双门、项目模型和 WebView2 浏览器范围/工期 |
| **D-R4** | CUA 授权默认范围：`once` 是否默认；`session/permanent` 是否默认开放；永久授权是否要求 Windows Hello/系统密码二次验证；按工具还是按工具+应用/窗口限定？ | 建议默认 `once`，允许 `session/permanent` 但永久需显式二次确认；首版按工具+项目/会话，应用/窗口级可后续增强。涉及 UX 与安全门槛 |
| **D-R5** | CUA 审批是否接受“最终同意必须在设备本地 UI，服务端 Chat 只能显示状态/审计”？是否允许远程/Web UI 作为唯一同意入口？ | **建议只允许设备本地**（云模式下服务端/Web 不能替代）；若要求 Chat UI 可批，必须定义设备绑定与安全证明，不建议首版 |
| **D-R6** | `network=offline` 下 CUA 是否仍整批拒绝（与旧语义一致）？`credential=isolated` 已确认必须拒绝 | 建议两者都整批拒绝（CUA 可经任意应用/浏览器外呼，不能证明离线）；若要离线只读 CUA，需新安全模型 |
| **D-R7** | 是否接受首版不做独立 Device Browser 通道、浏览器自动化改走 CUA？ | 建议接受；否则需 WebView2 嵌入宿主、CSP/导航白名单、DOM 操作语义与独立里程碑 |
| **D-R8** | API Key 登录是否在首版支持？（旧文案提到，但 Rust 客户端/网关当前没有） | 建议首版仅账号密码并改文案；若必须 API Key，增加服务端认证/撤销/审计（不能复用 Provider API key） |
| **D-R9** | cua-driver 包体约 55.8 MiB 与 PRD 安装包 ≤40MB 的冲突：接受重定基线、压缩优化，还是改为可选下载（牺牲内置离线）？ | 用户已决定内置；建议 M1 重测后**重定安装包目标**或优化压缩；不要悄悄把驱动变可选/缩小功能 |
| **D-R10** | 自签名安装器/更新验签密钥由谁持有、轮换策略；服务端最低版本强制策略是否允许强制升级提示？永久/会话授权的密钥/备份策略 | 需要密钥托管/轮换方案；验签公钥不可从 config/env 读取。强制升级只提示 GitHub Release，不下发代码 |
| **D-R11** | 管理员/Elevated 下启动 Chiron 时 CUA 是拒绝还是允许？锁屏/UAC 的失败语义是否按 §4.3 严格处理？ | 建议默认拒绝 CUA 并要求普通权限运行；锁屏/安全桌面一律拒绝，不承诺 UAC 自动确认 |
| **D-R12** | 是否接受“旧协议 v1 不隐式兼容、仅显式 legacy 适配器”？若 D-R1 选 A，是否接受 v1 已知限制（URL 票据/旧安全模型/旧写租约）？ | 建议只做 v2；兼容 A 会拖慢安全目标，需明确期限与退出条件 |
| **D-R13** | 设备身份/授权在应用更新、重装、Windows 用户切换/漫游配置下的保留语义；设备列表/重命名/撤销是否首版必须有（建议撤销必须有） | 建议保留设备身份跨更新、DPAPI 用户绑定；设备撤销必须作为发布门禁；旧设备不导入 |
| **D-R14** | 是否接受首版“不使用系统/环境代理（直连 API/WS/GitHub）”的边界？企业代理是否为首版需求？ | 当前客户端已 `no_proxy()`；若需要代理，应设计受控配置文件项与 SSRF 评估，不能靠 env 偷加 |

---

## 10. 证据索引（相对链接）

- PRD：[安全与合规 §10](../docs/prd-gpui-kit-rewrite.md)、[架构/审批/工具 §5.4](../docs/prd-gpui-kit-rewrite.md)、[团队 M5](../docs/prd-gpui-kit-rewrite.md)、[待确认决策 §15](../docs/prd-gpui-kit-rewrite.md)
- DSH 执行跟踪：[§4 当前缺口](../docs/dsh-visual-redesign.md)、[§6 轮次](../docs/dsh-visual-redesign.md)
- 旧桌面： [main.cjs](../frontend-vue/electron/main.cjs)、[config.cjs](../frontend-vue/electron/config.cjs)、[device-identity.cjs](../frontend-vue/electron/device-identity.cjs)、[device-fs.cjs](../frontend-vue/electron/device-fs.cjs)、[device-cua-driver.cjs](../frontend-vue/electron/device-cua-driver.cjs)、[device-browser.cjs](../frontend-vue/electron/device-browser.cjs)
- 旧服务端：[device_fs_ticket.go](../internal/api/device_fs_ticket.go)、[device_fs.go](../internal/api/device_fs.go)、[device_cua.go](../internal/api/device_cua.go)、[device_browser.go](../internal/api/device_browser.go)、[device_write_lease.go](../internal/api/device_write_lease.go)
- 旧引擎：[use_capability.py](../python-engine/app/tools/use_capability.py)、[cua_device.py](../python-engine/app/tools/cua_device.py)、[device_context.py](../python-engine/app/tools/device_context.py)、[isolation_policy.py](../python-engine/app/isolation_policy.py)、[tool_policy.py](../python-engine/app/agent/tool_policy.py)、[plugins/builtin.py](../python-engine/app/plugins/builtin.py)、[mcp/client.py](../python-engine/app/mcp/client.py)
- Rust： [desktop/main.rs](../rust/crates/chiron-desktop/src/main.rs)、[desktop/runtime.rs](../rust/crates/chiron-desktop/src/runtime.rs)、[desktop/config.rs](../rust/crates/chiron-desktop/src/config.rs)、[gateway/router.rs](../rust/crates/chiron-gateway/src/router.rs)、[gateway/agent.rs](../rust/crates/chiron-gateway/src/agent.rs)、[gateway/config.rs](../rust/crates/chiron-gateway/src/config.rs)、[engine/tool.rs](../rust/crates/chiron-engine/src/tool.rs)、[engine/runtime.rs](../rust/crates/chiron-engine/src/runtime.rs)、[platform/secret.rs](../rust/crates/chiron-platform/src/secret.rs)、[store/store.rs](../rust/crates/chiron-store/src/store.rs)、[client/http.rs](../rust/crates/chiron-client/src/http.rs)、[client/client.rs](../rust/crates/chiron-client/src/client.rs)、[ui/pages/login.rs](../rust/crates/chiron-ui/src/pages/login.rs)、[ui/pages/settings.rs](../rust/crates/chiron-ui/src/pages/settings.rs)
- 打包/许可：[THIRD_PARTY_NOTICES.md](../THIRD_PARTY_NOTICES.md)、[desktop-local prepare_cuadriver.py](../desktop-local/scripts/prepare_cuadriver.py)、[bundled cua-driver notices](../frontend-vue/assets/cua-driver/win32-x64/THIRD_PARTY_NOTICES.md)、[旧栈退役就绪盘点](legacy-retirement-readiness.md)
- 契约：[http-routes.json](../contracts/http-routes.json)、[desktop-ipc.json](../contracts/desktop-ipc.json)、[sse-families.json](../contracts/sse-families.json)

---

*本报告仅新增文件 `reports/production-remote-cua-design.md`，未修改代码、现有 docs、CI、Cargo 或配置，未运行 cargo/浏览器/CUA，未 commit/checkout/stash/push。*
