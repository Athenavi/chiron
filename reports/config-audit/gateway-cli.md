# Chiron 网关与 CLI 配置审计：环境变量、硬编码数值与迁移建议

- 仓库：`D:\desket\compare\chiron`，分支 `gpui-kit`
- 快照：HEAD `1068f377e088`（`2026-12-30`，工作树存在他人预先修改：`rust/crates/chiron-gateway/src/models.rs`、`provider_registry.rs` 等；本报告按当前工作树行号引用）
- 范围：`rust/crates/chiron-gateway/src/**`、`rust/crates/chiron-cli/src/**`、两者 `Cargo.toml`/测试，以及被网关直接引用的 `chiron-engine`/`chiron-store` 默认值与限制常量。为核对接线缺口，仅旁证性查看 `chiron-desktop` 的构造点和 `chiron-client` 的重复常量；不对桌面、客户端、旧 Electron/Vue/Go/Python 栈下结论。
- 方法：只读 `git grep`/`read`/轻量只读命令；未运行 `cargo`、未启动服务/浏览器/CUA、未读取或打印任何 `.env` 或凭据值、未修改代码/CI/其他文档、未提交。本报告是唯一新增文件。
- 口径：不把测试夹具（如 `TEST_PROVIDER_KEY`、CLI 测试里的假 key）当作生产问题；“当前是否消费”按 `chiron-cli serve` 的调用图判定，不把 `Config::from_lookup` 单测当成生产接线。

## 0. 摘要

1. **声明了 25 个自有环境变量，但生产 CLI 只消费其中 5 个。** 网关 `config.rs` 声明 22 个 `CHIRON_GATEWAY_*`；`chiron-cli` 声明 3 个 `CHIRON_OPENAI_*`。`chiron-cli serve` 只调用 `with_market_index_from_env()`、`with_media_root_from_env()` 和 `load_agent_mode()`，其余 **20 个网关变量的 env 均不被读取**（bind 由监听结果显式赋值，其余保持默认值；`rust/crates/chiron-cli/src/server.rs:276-283`、`405-409`）。更关键的是，**`Config::from_env()` 在 `rust/crates` 生产代码中没有调用者**，只在定义中出现，单测走的是 `from_lookup`（`rust/crates/chiron-gateway/src/config.rs:550-552,555-663,866-1061`）。
2. **这不是“环境变量太多”而已，而是配置静默失效。** 运维设置 `CHIRON_GATEWAY_CORS_ORIGINS`、`..._LOCAL_BOOTSTRAP=false`、超时、请求体上限、登录限流后，`chiron-cli serve` 和桌面内嵌网关都不会采用，且 CLI 帮助里根本不列出这些变量。
3. **Agent 仍被两个环境变量卡住。** 即使后台已通过 `/v1/models/providers` 配好默认 Provider，`agent.rs` 仍先要求 `state.agent()` 存在（`agent.rs:654`），之后才解析数据库注册表（`agent.rs:695-713`）；而 CLI 只在 `CHIRON_OPENAI_API_KEY` + `CHIRON_OPENAI_MODEL` 同时存在时才注入 `AgentService`（`provider.rs:116-131`、`server.rs:295-345`）。因此 **数据库 Provider 还不能让一个“零环境变量”的桌面安装运行 Agent**，回合会 503。
4. **两套 Provider 配置并存且可见性不一致。** `GET /v1/models` 只读环境变量构造的 `AgentService`（`models.rs:176-188`），实际回合优先用数据库默认 Provider（`agent.rs:695-713`）；同一时刻 UI 展示与运行时使用可能不是同一个 Provider。
5. **密钥只能通过环境变量提供。** 数据库 Provider 记录里的 `apiKeyEnv` 是环境变量名，构造时再 `std::env::var` 取值（`provider_registry.rs:58-69`）；注册表每次列表/回合都会按任意名字读取环境。Windows 桌面没有 OS 凭据存储/DPAPI 接入点，环境变量名由 `chiron-store` 限制为最多 64 字符，但没有 secret store 抽象。
6. **路由路径只做了一半可配，且不应做成运维配置。** 10 个路由组可在 `Config` 中改名，但 `/v1/auth/profile`、`/v1/auth/password`、`/v1/memories`、插件/市场/媒体/技能/Agents/Admin 等仍是硬编码；CLI 静态托管层硬编码 `/v1` 与 `/healthz` 做网关分流（`chiron-cli/src/web.rs:38-40,140-147`）。这些是客户端/服务端协议契约，建议保留为编译期常量并退休对应环境变量，而不是继续加配置。
7. **分类数量（按 25 个自有变量）：**
   - **可直接消除**（保留常量/既有 CLI 参数）：**11 个** = 10 个路由路径 + 1 个 `BIND_ADDR`（桌面固定回环；服务器用 `--bind` 或启动配置文件）。
   - **转入配置文件/后台设置**：**11 个** = 5 个运行时参数（请求体上限、请求超时、回合超时、SSE 心跳、CORS）+ 2 个部署路径（Market 索引、媒体根）+ 1 个安全开关（本地免口令引导）+ 3 个登录限流参数。
   - **由 Provider 设置 + 秘密存储替代**：**3 个** `CHIRON_OPENAI_*`（key 进 OS secret store，model/base URL 进 Provider 记录）。
   - 目标：**默认 Windows 桌面路径 0 个必需环境变量**；环境变量仅作为服务器/CI 的显式引导或开发兜底，并去重为单一配置来源。
   - 另有**不定数量**的动态变量名：Provider 记录的 `apiKeyEnv` 可引用任意进程环境变量，不计入 25，但属于“秘密只能靠 env”的同一问题。

## 1. 生产装配与读取时机

### 1.1 网关

- `Config` 字段与默认值：`rust/crates/chiron-gateway/src/config.rs:467-546`。
- `Config::from_env()/from_lookup()` 的解析：`config.rs:550-663`；每个值只在**构造时**读取一次。严格解析：空值、0 值（按字段要求）、非法布尔/地址/路径都会报错（`config.rs:695-768`）。
- `Gateway::serve(Config)` 不读 env（`rust/crates/chiron-gateway/src/server.rs:22-43`），只接收调用方传入的 `Config`。
- `AppState` 持有 `Config` 与按限流参数构造好的 `LoginRateLimiter`（`lib.rs:148-170,180-185`），`Config` 不共享可变；路由层在 `router(state)` 时把路径、超时、请求体上限、CORS 一次性捕获进 Router（`router.rs:132-194,326-415`）。

### 1.2 CLI

- `chiron-cli serve` 的唯一生产入口：`main.rs:33-36` → `server::serve`（`server.rs:405-410`）。
- Agent 配置在 `bind` 之前通过 `load_agent_mode()` 读取（`server.rs:405-408`），即启动时一次。
- 网关 `Config` 在 `bind` 中途构造：
  ```text
  server.rs:276-283
  Config { bind_addr: local_addr, ..Config::default() }
      .with_market_index_from_env()
      .with_media_root_from_env()
  ```
  **只有这三个字段/两个调用被赋值或接线；其余字段全部来自 `Config::default()`。**
- 顺序值得注意：`TcpListener::bind`（`server.rs:259-267`）和 `SqliteStore::open`（`269-275`）发生在两个环境变量校验之前；非法 `CHIRON_GATEWAY_MARKET_INDEX`/`MEDIA_ROOT` 会在端口已绑定、数据库已创建/迁移后才失败。不是数据损坏，但错误发现偏晚。
- 桌面内嵌网关是同一模式（旁证，超出本次主范围）：`rust/crates/chiron-desktop/src/runtime.rs:270-277` 也是 `Config { bind_addr, ..Config::default() }` + 同样两个 helper；因此 CLI 的 20 个静默失效项在桌面内嵌路径同样成立。
- **没有发现**网关/CLI 读取 `.env` 文件、配置文件或 `RUST_LOG` 的代码。环境变量只能由启动进程的环境提供；对从资源管理器启动的 Windows 桌面是不可依赖的通道。

### 1.3 实际消费矩阵

| 消费点 | 消费的变量 | 时机 |
|---|---|---|
| `chiron-cli serve` → `with_market_index_from_env` / `with_media_root_from_env` | `CHIRON_GATEWAY_MARKET_INDEX`、`CHIRON_GATEWAY_MEDIA_ROOT` | 启动（在 bind/DB open 之后） |
| `chiron-cli serve` → `load_agent_mode` | `CHIRON_OPENAI_API_KEY`、`CHIRON_OPENAI_MODEL`、`CHIRON_OPENAI_BASE_URL` | 启动（bind 之前） |
| `Config::from_env()` | 22 个 `CHIRON_GATEWAY_*` | **没有生产调用者**；单测用 `from_lookup` |
| `provider_registry` | 记录中任意 `apiKeyEnv` 名字 | 每次 `credential_configured`（列表/详情请求）与每次回合构造 Provider 时 |

## 2. 环境变量清单（25 个自有名称）

列说明：
- “CLI 消费”指 `chiron-cli serve` 是否真的读取；`—` 表示只定义在 `Config::from_env`，而该函数无生产调用者。
- 默认值来自 `Config::default()`；secret 指值本身是秘密。“目标”是建议迁移后的归属；“重启”指按当前代码结构是否需要重启才能生效（第 6 节说明如何安全地实现）。

### 2.1 网关监听、运行时与部署路径

| # | 名称 | 声明/读取位置 | 默认值 | CLI 消费 | 目标分类 / 键 | 是否需要重启 | 秘密 | 备注 |
|---:|---|---|---|---|---|---|---|---|
| 1 | `CHIRON_GATEWAY_BIND_ADDR` | `config.rs:121,561-569` | `127.0.0.1:8080` | 否 | 启动配置 `bootstrap.bind_addr`（仅独立服务器）；桌面固定回环临时端口 | 是 | 否 | CLI 只认 `--bind`（`args.rs:281`）；`--allow-non-loopback` 是安全闸门，不是配置默认值 |
| 2 | `CHIRON_GATEWAY_MAX_BODY_BYTES` | `config.rs:123,571-587` | `65536`（64 KiB） | 否 | `gateway.runtime.max_body_bytes` | 是 | 否 | 路由层一次性捕获；必须 >0；媒体路由单独上限（见第 3 节） |
| 3 | `CHIRON_GATEWAY_REQUEST_TIMEOUT_SECS` | `config.rs:125,589-592` | `15` 秒 | 否 | `gateway.runtime.request_timeout_secs` | 是 | 否 | 覆盖普通有限响应；不覆盖 SSE/回合（`router.rs:326-330,355-377`） |
| 4 | `CHIRON_GATEWAY_TURN_TIMEOUT_SECS` | `config.rs:127,594-597` | `300` 秒 | 否 | `gateway.runtime.turn_timeout_secs` | 是（当前） | 否 | 到点取消并落 `cancelled`；长回合超过 5 分钟会被取消，生产不可调 |
| 5 | `CHIRON_GATEWAY_SSE_HEARTBEAT_SECS` | `config.rs:129,599-602` | `15` 秒 | 否 | `gateway.runtime.sse_heartbeat_secs` | 是 | 否 | 最小生效值 1ms（`config.rs:71-72,689-692`） |
| 6 | `CHIRON_GATEWAY_CORS_ORIGINS` | `config.rs:131,604-606` | 空（不安装 CORS 层） | 否 | `gateway.runtime.cors_origins`（列表） | 是 | 否 | 来源校验见 `config.rs:823-854`；空值/非法来源的处理见备注 |
| 7 | `CHIRON_GATEWAY_HEALTH_PATH` | `config.rs:133,608-610` | `/healthz` | 否 | **保留常量**（协议） | — | 否 | CLI 健康检查与静态托管都用常量（`health.rs:10,72-76`；`web.rs:39`） |
| 8 | `CHIRON_GATEWAY_EVENTS_PATH` | `config.rs:135,611-613` | `/v1/events` | 否 | 保留常量 | — | 否 | SSE 路由契约 |
| 9 | `CHIRON_GATEWAY_AUTH_SESSION_PATH` | `config.rs:137,614-616` | `/v1/auth/session` | 否 | 保留常量 | — | 否 | 登录/读取/登出契约 |
| 10 | `CHIRON_GATEWAY_SESSIONS_PATH` | `config.rs:139,617-619` | `/v1/sessions` | 否 | 保留常量 | — | 否 | 子路由（messages/turns/approvals/cancel）拼接自它 |
| 11 | `CHIRON_GATEWAY_PREFERENCES_PATH` | `config.rs:141,620-622` | `/v1/preferences` | 否 | 保留常量 | — | 否 | 用户偏好 API 契约 |
| 12 | `CHIRON_GATEWAY_USAGE_PATH` | `config.rs:143,623-625` | `/v1/usage` | 否 | 保留常量 | — | 否 | |
| 13 | `CHIRON_GATEWAY_NOTIFICATIONS_PATH` | `config.rs:145,626-628` | `/v1/notifications` | 否 | 保留常量 | — | 否 | 子路由 read/read-all/clear-read/clear-all 都拼接自它 |
| 14 | `CHIRON_GATEWAY_MODELS_PATH` | `config.rs:147,629-631` | `/v1/models` | 否 | 保留常量 | — | 否 | `/probe`、`/providers*` 拼接自它 |
| 15 | `CHIRON_GATEWAY_WORKSPACE_PATH` | `config.rs:149,632-634` | `/v1/workspace` | 否 | 保留常量 | — | 否 | `/tree`、`/file` 拼接自它 |
| 16 | `CHIRON_GATEWAY_KNOWLEDGE_PATH` | `config.rs:151,635-637` | `/v1/knowledge` | 否 | 保留常量 | — | 否 | bases/documents/search 拼接自它 |
| 17 | `CHIRON_GATEWAY_MARKET_INDEX` | `config.rs:153,638-640,669-674`；`cli/server.rs:280-281` | `None`（Market 未配置） | **是** | `gateway.paths.market_index`（桌面 app 配置/服务器配置） | 是 | 否 | 须绝对路径且 ≤4096 字节；文件读取上限 512 KiB；不是任意客户端路径 |
| 18 | `CHIRON_GATEWAY_MEDIA_ROOT` | `config.rs:158,641-643,682-687`；`cli/server.rs:282-283` | `None`（媒体未配置，路由 500） | **是** | `gateway.paths.media_root` | 是 | 否 | 须绝对路径且 ≤4096 字节；启动时打开 MediaVault（`lib.rs:254-265`） |
| 19 | `CHIRON_GATEWAY_LOCAL_BOOTSTRAP` | `config.rs:162,644-646` | **`true`** | 否 | `gateway.security.local_bootstrap_enabled` | 是（当前） | 否 | 生产 CLI 设为 `false` 也无效；只在 `router.rs:855-857` 作为免口令入口开关读取，且另受来源回环闸门约束 |
| 20 | `CHIRON_GATEWAY_LOGIN_RATE_LIMIT_MAX_ATTEMPTS` | `config.rs:164,647-650` | `10` 次 / 窗口 | 否 | `gateway.security.login_rate_limit.max_attempts`（硬边界内） | 是（当前） | 否 | 达到阈值后 429，见第 3.2 节 |
| 21 | `CHIRON_GATEWAY_LOGIN_RATE_LIMIT_WINDOW_SECS` | `config.rs:166,651-656` | `900` 秒（15 分钟） | 否 | `gateway.security.login_rate_limit.window_secs` | 是（当前） | 否 | 固定窗口从该键首次尝试开始，不随失败延长 |
| 22 | `CHIRON_GATEWAY_LOGIN_RATE_LIMIT_MAX_KEYS` | `config.rs:168,657-660` | `10000` 个键 | 否 | `gateway.security.login_rate_limit.max_keys` | 是（当前） | 否 | 进程内有界表；满时淘汰最旧窗口；非跨实例共享 |

关于第 6 项：`parse_origins` 对空字符串会报错（变量存在但为空），而逗号分隔后全部为空时得到空列表，等同关闭；列表中的非法来源测试中直接报错（`config.rs:824-841`）；`cors_layer` 对绕过 `from_env` 直接构造的非法来源会记录 warning 并跳过（`router.rs:453-487`）。若未来从配置文件读，必须统一这两种行为，避免“配置了但被静默忽略”。

### 2.2 CLI Agent / Provider 环境变量

| # | 名称 | 声明/读取位置 | 默认值 | CLI 消费 | 目标分类 / 键 | 是否需要重启 | 秘密 | 备注 |
|---:|---|---|---|---|---|---|---|---|
| 23 | `CHIRON_OPENAI_API_KEY` | `cli/provider.rs:12,116-119`；`server.rs:405-408` | 无；缺失则 Agent disabled | **是** | 秘密存储（Windows Credential Manager/DPAPI 或既有密钥后端）；Provider 记录只保存引用，如 `credential_ref = "wincred:chiron/provider/<id>"` | 替换后下一回合生效（按当前 Provider 构造时机） | **是** | 不落日志/错误/Debug（`provider.rs:66-74,172-244`）；`serve` 会继续启动但 turns 503 |
| 24 | `CHIRON_OPENAI_MODEL` | `cli/provider.rs:14,117-130` | 无；缺失则 Agent disabled | **是** | Provider 记录 `default_model`（数据库已有该字段与管理 API） | 热（数据库记录一旦能独立于 env 启用 Agent） | 否 | 与 key 必须同时非空；目标不再要求环境变量 |
| 25 | `CHIRON_OPENAI_BASE_URL` | `cli/provider.rs:16,132` | `https://api.openai.com/v1` | **是** | Provider 记录 `base_url`（数据库已有；产品默认值保留常量） | 热 | 否 | 未设置或空白用默认；不支持内嵌凭据/query/fragment（引擎校验） |

**不定数量的间接秘密变量：**

- 网关 `provider_registry.rs:58-69` 的 `credential_configured` 与 `build_provider` 直接按 Provider 记录的 `api_key_env` 名称调用 `std::env::var(name)`。`api_key_env` 由 `chiron-store` 限制为最多 64 字符（`rust/crates/chiron-store/src/models.rs:27`）。
- 读取时机：列表/详情请求判断 `credentialConfigured` 时读；每次回合调用真实 Provider 前再读。真正秘密值只在进程内使用，不写库/不返回；记录只存名字（`models.rs:239-257`、`provider_registry.rs:1-5`）。
- 这是比 25 个固定名称更广的环境依赖：管理员可以在 UI/API 中填任何变量名，但没有安全凭据后端，也无法导出/轮换/审计具体 secret 引用。目标用统一 `credential_ref`（带 scheme 的引用）替代裸环境变量名；环境变量引用只作为开发/CI/服务器兜底。

### 2.3 秘密与可见性

- **秘密引用**：25 个自有变量中只有 `CHIRON_OPENAI_API_KEY` 的值是秘密；网关 22 个里没有秘密值。`apiKeyEnv` 是秘密的**名字**，名字本身不敏感，但指向的秘密仍仅存在 env，且可作为任意环境变量读取（见上）。
- **UI/配置不可见**：CLI 帮助只列出了 `CHIRON_OPENAI_*`（`args.rs:177-182`），没有列出任何 `CHIRON_GATEWAY_*`；网关/CLI 没有通用“读取/修改当前运行时配置”的 HTTP 接口；在 `router.rs` 的路由注册（`197-330`）中没有 `settings/config` 路由。桌面现有 `config.json` 只有 `api_base_url` 和 `request_timeout_secs`（旁证，`chiron-desktop/src/config.rs:13-24,34-48`），不承载网关运行时配置。
- 后台能看到/改到的只有数据库 Provider 记录（`/v1/models/providers*`）与用户/角色/偏好/插件等业务设置；网关超时、限流、CORS、本地引导、部署路径都没有后台入口。
- 因此运维目前只能通过 **改动代码/重建** 或 **修改 CLI 参数** 来调整少数项；环境变量文档中承诺的网关项在 CLI 上大多不可见、不可用、不可审计。

## 3. 硬编码配置与数值清单

表列：位置 → 当前值/行为 → 现在如何修改 → 目标类型/键 → 生效方式与备注。没有写“目标配置键”的，表示建议保留为常量（理由见第 4 节）。

### 3.1 监听、路径、CORS、传输

| 需求类别 | 位置与当前值 | 现状如何改 | 目标归类 / 建议 | 备注 |
|---|---|---|---|---|
| 监听地址 | `config.rs:18-22`：`127.0.0.1:8080`；`cli/args.rs:281` 默认同样值；`cli/server.rs:259-267` 绑定；`validate_bind` 拒绝非回环除非显式 flag（`server.rs:35-47`） | CLI `--bind`；非回环还需 `--allow-non-loopback`；桌面写死回环临时端口（`desktop/runtime.rs:261-267`） | `bootstrap.bind_addr`（独立服务器 CLI/配置文件）；桌面固定“回环+系统分配端口” | 重启；保留回环优先安全闸门；端口 `0` 可让系统分配 |
| 网关路由路径 | 可配 10 组：`config.rs:78-101`；路由装配 `router.rs:135-193`。硬编码：`/v1/auth/profile`、`/v1/auth/password`（`router.rs:205-206`）、`/v1/memories`（`router.rs:164`）；`/v1/plugins*`（`plugins.rs:42-44`）、`/v1/market*`（`market.rs:76-78`）、`/v1/media`（`media.rs:58`）、`/v1/skills`（`skills.rs:45`）、`/v1/agents`（`agents.rs:63`）、`/v1/knowledge` 子路由拼接、`/v1/admin/*`（`admin.rs:58-62`） | 只能通过 `Config` 字段/不完整的 env；CLI 完全不消费这 10 个 env | **保留为契约常量并退休 10 个 path env**；如未来要白标/反代前缀，只设一个全局 `gateway.base_path` 并同步客户端版本 | 10 个路径间无唯一性/冲突校验，`normalize_path` 仅补 `/`（`config.rs:856-863`）；路径可含 `{}` 捕获语法，任意改名会改变路由/鉴权语义。若真要可配，启动时必须做 allowlist、唯一性、前缀/参数冲突与客户端版本校验 |
| CLI 健康检查路径/默认基址 | `health.rs:17`：`http://127.0.0.1:8080`；路径用常量 `/healthz`（`health.rs:10,72-76`） | `health --url`；CLI 没有读网关配置 | CLI 运维入口：目标 URL 由“当前生效配置”推导，或继续 `--url`；超时保留默认/可选 flag | 若将来 bind 可配，health 默认值必须跟随同一配置来源，不能各自维护 8080 |
| CLI 静态 Web 分流 | `web.rs:38-40`：`index.html`、`/v1`、`/healthz`；分流 `web.rs:140-147` | 写死；`--web-dir` 只指定根目录 | 与路由契约保持同一编译期常量；不开放为运维设置 | 只有 `/healthz` 和 `/v1` 走网关，若有人把路由 env 真接上，静态层会把改名前缀当 SPA 回退；这是“半可配路由”的直接冲突 |
| CORS 来源 | `config.rs:131,604-606`；`router.rs:194,411-413,453-487` | 生产 CLI 上环境变量无效；只能改代码 | `gateway.runtime.cors_origins`（配置/后台） | 重启；默认空=不装 CORS。允许的方法/头（GET/POST/PUT/PATCH/DELETE；Authorization/Content-Type/Cache-Control/Last-Event-ID）是协议契约，保留常量（`router.rs:469-485`）；没有 `max_age` 配置 |
| 请求体上限 | `config.rs:29`：`64 * 1024`；`router.rs:133,379-390` 全局层；`Content-Length` 预检 `418-451` | 生产 CLI 上环境变量无效 | `gateway.runtime.max_body_bytes`（默认保留 64 KiB） | 重启；媒体路由独立 707,244 字节左右上限（见下） |
| 消息正文上限 | `config.rs:35`：`48 * 1024`；`router.rs:1736` | 改代码 | 保留与 body 的关联约束；若要可调，必须与 body 上限一起校验 | 注释明确要求 ≤ 默认 body；若只调大 body 不调消息上限，用户得到 400 而非 413（API 语义不一致）。建议保持常量或由同一运行策略派生并在启动时校验 |
| 媒体上传上限 | `chiron-store/src/media.rs:47` 512 KiB；`media.rs:66-72` 派生 base64 699,052 字节、body 707,244 字节；`router.rs:332-354` 独立层 | 改 store/网关常量并重新编译；env 不可达 | 安全/协议上限，保留常量；未来若做配额，必须同步客户端 `chiron-client/src/media.rs:21-29` 与协议校验 | 客户端硬编码同一上限；单改服务端会破坏客户端校验/错误体验 |
| 超时/心跳 | 请求 15s（`config.rs:38-41`）；回合 300s（`47-50`）；SSE 心跳 15s，下限 1ms（`53-57,71-72`）；探活 10s 与被 `request_timeout` 取小（`106-108`、`models.rs:223,650`） | 生产 CLI 上 env 无效；探活上限不可单独改 | `gateway.runtime.request_timeout_secs`、`turn_timeout_secs`、`sse_heartbeat_secs`；探活可设 `gateway.providers.probe_timeout_secs`（有硬上限） | 均需重启（Router/SSE 参数在启动时捕获）。探活 429 闸门见下 |
| 模型探活并发 | `models.rs:56-76,198-232`：全进程同时只允许 1 个真实探活；冲突返回 429 `probe_in_progress`（`config.rs:278-281`） | 不可配 | 保留为安全/资源闸门常量（v1）；以后可做管理员可配并发，但需审计与硬上限 | 桌面单用户够用；多管理员部署可能误伤，属于后续运营需求而非当前生产 bug |
| 日志级别 | `gateway/server.rs:15-19`：硬编码 `LevelFilter::INFO`；CLI `main.rs:34` 初始化 | 无法改，无 `RUST_LOG`/env | `bootstrap.log_level`（桌面/服务器配置文件或 CLI flag） | 重启；生产排障需要，且不应靠环境变量；注意日志可能包含路径/模型名，需保持不打印密钥 |
| CLI 关闭宽限 | `cli/server.rs:33`：10s；`199-209` 超时后强制关闭 SSE 等长连接 | 改代码 | 低优先级：`bootstrap.shutdown_grace_secs` 或保留常量 | 重启；当前固定值合理，桌面主进程另有自己的宽限（旁证 `desktop/runtime.rs`） |
| CLI 健康检查超时 | `health.rs:19-21`：连接 3s、整请求 5s；不跟随重定向（`89-96`） | 改代码/无 flag | 低优先级：CLI 参数或 `cli.health.*`；不属网关运行时配置 | 属于运维 CLI 行为设计，可保留为默认常量 |

### 3.2 认证、安全与限流

| 需求类别 | 位置与当前值 | 现状如何改 | 目标归类 / 建议 | 备注 |
|---|---|---|---|---|
| 本地免口令引导 | `config.rs:427` 默认 `true`；`router.rs:855-877` 仅在配置为真且来源回环时铸造本地 owner | 生产 CLI/桌面 env 无效 | `gateway.security.local_bootstrap_enabled`；桌面默认 true、远程模式必须 false | 重启；当前配置构造后不可变。存在“CLI 加 `--allow-non-loopback` 后运维以为已用 env 关闭引导，实际仍启用”的风险（仍受来源 IP 回环检查，但同机反代/NAT 场景需评估） |
| 口令登录限流 | `config.rs:429-436`：10 次 / 900s / 10,000 键；`lib.rs:181-185,290-294` 构造；`login_rate_limit.rs:74-80` 零值钳位到 1；`router.rs:902-945` 429 + `Retry-After` | 生产 CLI env 无效 | `gateway.security.login_rate_limit.{max_attempts,window_secs,max_keys}`，带安全下限/上限；或保留默认常量 | 重启（限流器在 AppState 构造时拿参数，窗口/表是进程内状态）。安全语义：并发失败也不能越过阈值；单进程、不跨实例/重启共享；反代后按代理 IP 计数。**不要**允许后台把阈值设 0/关闭 |
| 会话令牌 TTL | `config.rs:397-400`：7 天 | 改代码 | 保留常量（v1）；若企业需要策略化，单独做安全策略并有硬边界 | TTL 是安全策略但影响已签发令牌/客户端会话，不适合作为普通运维项 |
| 密码摘要/随机数 | `config.rs:413-422`：Argon2id 内存 19456 KiB、t=2、p=1、输出 32B、salt 16B；令牌随机 32B；资源 id 16B | 不应可配 | **保留编译期常量** | 改变会影响已有摘要验证/令牌格式；属于安全不变量 |
| 口令/显示名规则 | `auth.rs:111,113,115`：显示名 128 字符、口令 8–128 字节；`config.rs:442` 会话标题 200 字符 | 不应作为部署配置 | 保留常量（API 校验契约） | 客户端也按这些边界校验；单独改服务端会制造不一致 |
| 本地默认账号/角色/权限 | `config.rs:377-412`：`owner@chiron.local`、角色名、权限串、默认租户 1、前缀等 | 不应可配 | 保留常量 | 数据兼容/安全模型；不是部署项 |

### 3.3 分页、搜索、文件与 Provider 限制

以下均为当前硬编码（多数在 `chiron-store` 中定义、网关复用，客户端另有副本）；**建议作为 API 契约/安全上限保留**，不要做环境变量或后台热改。若未来要“可运营调整”，必须先做版本化 API 与客户端同步，再考虑统一来源。

| 类别 | 位置与当前值 | 建议 |
|---|---|---|
| 会话分页 | `config.rs:438-440`：默认 20、最大 100；`router.rs:1099-1112,1440-1462` | 保留常量；每页条数上限是 DoS 防护与响应契约 |
| 通知分页 | `notifications.rs:15-21` + `store/src/model.rs:144`：默认 20、最大 100 | 保留；注意默认值在网关重复定义（见第 5 节） |
| 管理用户/审计 | `store/src/audit.rs:38-55`：默认 50、最大 100；搜索 100 字符；`admin.rs:65-73,354,440` | 保留；默认值/上限在 gateway 与 client 重复（`client/src/admin.rs:18-26`） |
| Agents/Skills/Knowledge/Memory | `store/src/agents.rs:34-52`、`skills.rs:30-50`、`knowledge.rs:32-52`、`memory.rs:29-41`：分页 20/100，搜索 100–200 字符、最多 8 个词，名称/正文/标签长度，Memory 每 owner 500 条，Skill 最多启用 8 个 | 保留；属于资源配额/输入校验。若做配额产品化，单独建 per-tenant 配额，不要混入网关 runtime |
| Market 目录 | `market.rs:76-104,495-497`：索引 512 KiB、最多 100 条分页 20/100、搜索 200 字符、指令 16 KiB、id/名称/描述等上限 | 保留；索引本身由部署路径指定，内容限制是安全边界 |
| 工作区文件 | `engine/src/workspace.rs:45-58`：读文件 512 KiB、列表 depth 1–3（默认 1）、limit 1–500（默认 100）、列表结果 32 KiB | 保留；文件资源读取限制是安全边界。CLI `--workspace` 只选择根目录，不能绕开这些上限 |
| Provider 记录 | `store/src/models.rs:23-33`：名称 100、base URL 2048 字符、`apiKeyEnv` 64 字符、模型最多 32 个/每个 200 字符、models JSON 8192 字节 | 保留校验上限；未来 `credential_ref` 的 scheme/长度要重新定义并有边界；不要开放无上限 |
| 侦听/日志/SSE 容量 | `config.rs:60,63`：广播容量 256、事件通道 64；`router.rs` TraceLayer 仅记录 method/path/status/latency（`393-409`） | 保留工程常量；不是运维旋钮 |
| 错误响应与文案 | `config.rs:174-329` 全部错误码/文案；各模块 `ERROR_*` | **保留常量**；对外稳定错误码是协议，不要做成可改文案。若需本地化/定制，应由客户端按 code 映射，而不是服务端配置任意字符串 |

### 3.4 Provider / 引擎默认值（相关依赖）

| 位置 | 当前值 | 现状与目标 |
|---|---|---|
| `chiron-cli/src/provider.rs:18,132` | 默认 `https://api.openai.com/v1` | 产品默认常量保留；真正每 Provider 的 base URL 应来自 Provider 记录并可后台修改；CLI 不应再要求 env |
| `chiron-engine/src/config.rs:319-331`；`openai.rs:124-127` | 连接 10s、响应 60s、流空闲 120s、连接池空闲 90s、错误体读取 5s；`OpenAiCompatibleConfig::new` 使用这些默认值 | CLI **没有任何** Provider 超时配置入口（`provider.rs:50-56` 用默认构造）；桌面端另有环境变量覆盖（旁证，`desktop/src/agent.rs:27-31,148-163`）。目标：每个 Provider / 全局高级设置可配 `providers.timeouts.{connect,response,idle,pool_idle}_secs`，有上下限；默认值作为编译期默认，配置变化在下次构造 Provider/下一回合生效，不能在流中途改 |
| `provider_registry.rs:66-105` | 每次解析默认 Provider 时新建 `OpenAiCompatibleProvider`（读取当前 env 密钥与数据库 base/model） | 设计上是“每回合读取默认 Provider”，因此数据库 Provider 的 base/model/key-env 改动对下一回合热生效；但受第 0 节 Agent env 闸门与秘密仅在 env 的限制。接入 secret store 后，轮换密钥可在下一回合生效 |
| `chiron-store` Provider 字段 | 记录保存 `kind/base_url/models/default_model/enabled/is_default/api_key_env`（见 `provider_registry.rs:136-149` 的测试夹具与 `provider_registry.rs:79-93`） | 模型/base URL 已可后台配置；**无需再引入第二套 Provider 配置文件**。缺的是“无需 env 的启用方式”和“秘密引用类型” |

## 4. 保留常量及理由（明确不建议配置化）

1. **路由路径与 HTTP 契约**：`/v1/*`、`/healthz`、SSE 路径、子路由拼法、SSE 事件名/数据（`ready`/`heartbeat`/`message`）、成功信封 `{success,data}`、状态码与错误码/文案。理由：客户端、CLI 静态托管、CLI 健康检查、外部集成和文档均编译/约定依赖；把它们变成逐路径 env 会制造“服务端换了、客户端没换”的不可诊断问题，且当前没有路由冲突校验。若企业需要路径前缀，另设单一、版本化、客户端同步的 `gateway.base_path`，不要暴露 10 个独立路径。
2. **安全不变量与密码学参数**：Argon2id 参数、密码/标题/显示名长度规则、令牌格式与随机字节数、盐长度、会话令牌 TTL（v1 先保留）、本地 owner 固定身份、默认租户、角色/权限字符串、RBAC 映射、回环来源判断。理由：改错会破坏认证/授权/存量数据兼容性，不能作为普通运营设置。
3. **协议上限与安全边界**：分页默认/最大、搜索长度/词数、消息/知识/记忆/技能/Agent/Provider 字段长度、文件上传/读取上限、工作区列表深度/结果字节上限、Market 索引与条数上限、SSE 广播容量、事件通道容量、错误截断长度、精确脱敏最小长度。理由：这些同时被客户端校验、存储 CHECK/校验和资源防护依赖；把它们开放为运维项会形成绕过客户端校验、DoS 或前后端不一致的开销。若需要“租户配额/大文件支持”，应作为独立的产品能力设计（版本化、客户端同步、迁移计划），而不是顺手加 env。
4. **默认值/产品默认**：`DEFAULT_THEME = chiron-dark`、`DEFAULT_LANGUAGE = zh-CN`（`preferences.rs:28-44`）、默认会话标题、默认 OpenAI Base URL、分页默认 20 等。理由：属于产品/契约默认；用户级偏好（主题/语言）已经有每用户 API 与存储，部署级环境变量不适合覆盖它们。设计系统 token 若存在于 UI crate，同理保留为编译期 token（不在本次 gateway/CLI 文件内）。
5. **实现/性能参数**：限流器表淘汰策略与窗口实现、通道容量、探活并发 1、`SHUTDOWN_GRACE_PERIOD`、健康检查 3s/5s、TraceLayer 字段、缓存/请求头（`Cache-Control: no-cache` 等静态响应头，`cli/web.rs:177-186`）。理由：无运营诉求时保持简单；确有 SLA 需求再按第 6 节进入配置，并先定义边界和审计。
6. **不建议配置化的“错误消息分组”**：错误码与文案常量。若未来需要定制/本地化，请按错误 code 在客户端映射，不要允许后台/配置文件覆盖服务端错误文案——那会削弱稳定契约并带来注入/泄露风险。

## 5. 重复、冲突与不可见项

### 5.1 重复与不一致（按影响排序）

1. **默认 `Config` 构造的复制**：`cli/server.rs:276-283` 与 `desktop/runtime.rs:270-277` 都手动 `Config { ..Default::default() }`，只接 Market/Media 两个 helper。结果是 20 个网关 env 在两条生产路径都静默无效，而 `Config::from_env()` 看起来“已支持所有 env”。这是最危险的重复（两套伪入口 + 一个死入口）。
2. **两套 Provider 配置源**：
   - 启动时 env → `AgentService`（`cli/provider.rs:102-143`、`server.rs:295-345`）。
   - 数据库中 `ProviderRecord`（管理员通过 `/v1/models/providers*` 管理）→ 每回合默认解析（`agent.rs:695-713`，`provider_registry.rs:108-128`）。
   - 回合有数据库默认时覆盖 env Provider，但 **Agent 是否可用仍看 env**（`agent.rs:654`）；`GET /v1/models` 只报告 env Agent（`models.rs:176-188`），不报告数据库默认 Provider。管理员会看到“configured:true（旧 env 配置）”而实际回合使用另一条记录，或配置了数据库 Provider 却仍 503。
3. **可配路由与固定路由/静态分流的冲突**：`Config` 暴露 10 组路径，但同 crate 还有多组硬编码 `/v1/...`；CLI 静态托管与健康检查按常量 `/v1`、`/healthz` 分流。即便把 env 全部接通，改 `HEALTH_PATH`/`SESSIONS_PATH` 等会导致 CLI 找不到健康检查、静态层把 API 路径当 SPA。当前因为 env 不生效而未暴露，但迁移时若只“接上 env”就会引入真实 bug。
4. **默认基址多份**：网关/CLI 默认 bind 8080（`config.rs:18-22`，`cli/health.rs:17`，`cli/args.rs` 帮助与测试）；桌面现有配置默认 API 基址却是 `http://127.0.0.1:8000`（旁证，`desktop/src/config.rs:21`），而桌面运行时实际用回环临时端口。三套默认值/意图不同，容易在排障/复制配置时出错。
5. **分页与媒体常量在 gateway/store/client 多处复制**：默认 20/最大 100 在多数模块重复；管理用户/审计默认 50；媒体 512 KiB 与 base64 699,052 在 `store/src/media.rs`、`client/src/media.rs`、`gateway/src/media.rs` 重复派生；`apiKeyEnv` 长度上限在 store，而变量读取在 gateway。当前数值一致，但没有任何跨 crate 单一来源/一致性测试。合同常量可复制，但需要 CI 校验或生成同源，避免单边修改。
6. **Provider 超时表面不一致**：CLI 完全不支持超时覆盖（`provider.rs:50-56`），桌面端有 `CHIRON_OPENAI_{CONNECT,RESPONSE,IDLE}_TIMEOUT_SECS`（旁证，`desktop/src/agent.rs:27-31,148-163`），而网关配置只知道自身的请求/回合超时。同类运行使用不同可调面，且桌面这几个变量不在本次 gateway/CLI 25 个范围内（说明实际环境依赖面更大）。
7. **数据库文件名重复**：CLI `DATABASE_FILE_NAME = "chiron.db"`（`cli/lib.rs:43`）与桌面 `STORE_FILE_NAME = "chiron.db"`（旁证 `desktop/runtime.rs:18`）；路径必须一致才能迁移/复用。属于低风险重复，可统一到 store 常量。
8. **默认值在测试里固化**：如 `config.rs:880-970`、`media.rs:684-690` 等只验证解析与常量关系；CLI 集成测试（`chiron-cli/tests/serve.rs`）用注入的 `AgentMode`/`ServerOptions`，没有验证真实二进制会消费哪些网关 env。这会让“配置看起来生效”的假象通过 CI。

### 5.2 环境变量有而配置/UI 不可见

- 全部 22 个 `CHIRON_GATEWAY_*`：不在 CLI 帮助；没有网关配置 API；桌面 `config.json` 不承载；22 个中 20 个生产不消费。用户无法知道“设置了是否生效”，也无法审计当前生效值（除日志间接观察）。
- 3 个 `CHIRON_OPENAI_*`：在 CLI 帮助可见，但没有后台 UI；数据库 Provider 记录的 `apiKeyEnv` 在 `/v1/models/providers` 响应中可见（名字），实际值按设计不可见。
- 网关没有提供“当前配置快照”的只读接口；启动日志只打印监听地址/数据库/工作区/模型等少量信息（`cli/server.rs:377-386`），不打印超时/CORS/限流/body 上限，排障时无法确认实际值。
- 直接后果：运维只能用环境变量“盲设”，或在 CLI 上误以为设置成功；生产桌面则根本无法让普通用户设置。

## 6. 建议的目标配置模型与迁移

### 6.1 命名空间与来源（建议稿，不是已实现事实）

原则：**启动前必须知道的**放本地启动配置；**运行期运维可调**的放管理员设置/受管配置，但 v1 统一标“重启生效”；**秘密从不放普通配置/DB 明文**；协议契约不进配置。

| 命名空间 / 键示例 | 内容 | 建议来源 | 生效 | 备注 |
|---|---|---|---|---|
| `bootstrap.*`：`data_dir`、`bind_addr`（独立服务器）、`web_dir`、`log_level`、`shutdown_grace_secs` | 进程启动前必须确定的项；桌面 `data_dir`/`bind_addr` 由应用固定（回环临时端口） | 桌面 app 管理的本地配置文件（现有 `config.json` 可扩展，需先设计 schema/校验/迁移）；独立 CLI 用 `--data-dir`/`--bind`/`--web-dir` 参数，可选启动配置文件 | 重启 | 数据库不可用/损坏时也必须能启动；不要放后台 DB 设置。`log_level` 不应再只能靠改代码 |
| `gateway.runtime.*`：`max_body_bytes`、`request_timeout_secs`、`turn_timeout_secs`、`sse_heartbeat_secs`、`cors_origins` | 传输/超时/限流层运营项 | 桌面：受管本地配置文件；独立/多用户：启动配置文件或管理员设置（但见“风险”） | 重启（v1） | 当前 Router/CORS/SSE/层在启动时捕获；做成热更新需重构为每次读取共享设置并重建层，风险高，不要在本次迁移里承诺 |
| `gateway.paths.*`：`workspace_root`、`media_root`、`market_index` | 部署级目录/索引路径 | 桌面：本地配置文件 + 目录选择器写入（仅本机管理员）；服务器：启动配置/受管配置 | 重启 | 必须继续做绝对路径、长度、目录存在/逃逸校验；不从客户端 API 接受任意路径，不把路径回显给普通用户 |
| `gateway.security.*`：`local_bootstrap_enabled`、`login_rate_limit.*` | 安全策略；仅管理员可改 | 桌面：本地配置文件（或系统级受管策略）；多用户：管理员设置 + 审计，需硬上下界 | 重启（当前限流器/Config 构造时机） | 远程/非回环模式默认 false；阈值不得设 0 或被任意关闭；限流仍是单进程内存语义，若未来多实例需单独设计 |
| `providers.*`（已有数据库记录）：`base_url`、`models`、`default_model`、`credential_ref`、`timeouts.*` | 每个 Provider 的业务配置 | SQLite 现有 Provider 表 + 管理员 API；扩展 `credential_ref`；超时是新增字段/能力 | 热（下一回合/下次构造） | 不建第二套 Provider 文件；必须消除“没有 env 就无 Agent”的 gating；`GET /v1/models` 与实际 runtime 解析用同一套逻辑 |
| `secrets.*`：按 Provider/引用 ID 存放的密钥 | 仅秘密值 | 优先 OS 凭据存储（Windows Credential Manager/DPAPI；PRD 已提出 DPAPI 目标）；服务器可用受管 secret store；**env 仅兜底** | 下一回合/下次构造；轮换不应要求重启 | 禁止明文写 config/DB/日志；引用名可出现在 DB/响应；env 回退需显式开关与去重，避免“UI 显示已配、实际读不到” |
| 保留为编译期 `const`（无配置键）：路由、错误码/文案、SSE 事件、认证/密码学参数、协议与分页/上传/字段上限、默认主题/语言、默认 OpenAI URL、默认超时值、通道容量 | 契约/安全/工程常量 | 代码 | 版本发布 | 若产品确需修改上限，走版本化 API 与客户端同步，不通过 env/后台悄悄改 |
| `cli.health.*`：`base_url`、`connect_timeout_secs`、`request_timeout_secs`（可选） | 健康检查 CLI 行为 | 由 CLI 解析的配置/flag；默认基址从同一生效配置推导 | 每次进程 | 不属于网关运行时设置；可保留常量默认 |

**关于持久化实现的风险提示（不要直接假设可用）**：
- 目前 gateway/CLI **没有**通用运行时设置存储或配置文件加载器；仓库仅有桌面 `config.json`（仅两个键）以及各业务域自己的 SQLite 表/偏好。把网关配置存入 DB 需要新增迁移、校验、审计、并发/多实例一致性、备份回滚、损坏降级；而启动前参数（data_dir/bind/log）存入尚未打开的 DB 会产生循环依赖。建议启动项留本地配置，运行项再评估 DB/管理员设置。
- 配置存入 DB 后，若设置变更但 Router/层未重建，会出现“UI 显示新值、实际仍用旧值”；必须要么显式标重启待生效并展示生效快照，要么做完整的共享状态 + 原子切换设计，不要伪热更新。
- 桌面本地配置文件受当前 OS 用户写权限控制；它能降低配置门槛，但不等于管理员强制策略。需要强制策略的场景应使用系统受管位置/策略，且不要在没有设计前假定具备多租户隔离。
- secret 存 DB 需信封加密/KMS 才安全；更现实的 Windows 桌面方案是 OS 凭据库（DPAPI/凭据管理器）并保留 env 兜底用于服务器/CI。PRD 提到 DPAPI/KMS 方向，但本次代码中**没有**该实现，迁移前要单独立项与测试。

### 6.2 建议迁移批次（不改变当前代码，仅建议顺序）

**批次 0（配置止血，先可验证）**
- 选一个“生效配置来源”并让 `chiron-cli serve` 与桌面使用同一解析路径；消除“两个 `..Default::default()` + 一个无人调用 `from_env`”的分叉。
- 对仍未接线的 20 个 env：要么真正接线并加集成测试，要么在 CLI/文档中明确标为不支持并移除；**不要保留静默 no-op**。迁移期旧 env 被设置时至少打 warning（不打印值）。
- 添加测试：启动真实 CLI 绑定并断言实际生效的 body 限制/超时/CORS/健康路径；无 env 启动不失败；无效值在 bind/DB 副作用前失败。

**批次 1（Provider 与秘密，P0）**
- 拆开“AgentService 可用性”和“Provider 配置来源”：先构造 Agent 运行时骨架，再按每回合从注册表/secret 解析 Provider；没有 env key 也能启用并返回配置错误（而非 503 永久禁用），或至少允许数据库 Provider 独立启用。
- 引入 `credential_ref`（如 `env:`/`wincred:`/`dpapi:`/`vault:` scheme），保留 env 引用兼容；接入 Windows 凭据存储与轮换，保留精确脱敏与“不进入日志/错误/响应”的测试。
- 统一 `GET /v1/models`、`/v1/models/providers` 与实际回合解析的生效视图；显示随 Provider 变化的模型/base URL/是否已配凭据，绝不返回密钥。

**批次 2（运行时可调项，P1）**
- 把 `gateway.runtime.*`（body/timeout/heartbeat/CORS）、`gateway.paths.*`、`gateway.security.*` 迁入启动配置文件/后台设置，并加边界与启动时校验（`message_content_max <= max_body`、CORS 来源格式、路径绝对/规范化、限流阈值下限）。
- v1 统一“修改后重启生效”，UI/日志明确展示当前生效值与待重启标记；不要在本批次尝试 CORS/路由层热更新。
- 将日志级别、CLI 关闭宽限、Provider 超时（含 CLI 缺失的覆盖）纳入同一配置设计或明确列为 CLI 行为常量；不要继续用桌面专属 env 造成分叉。
- CLI `health`/静态托管与网关共享路由契约常量；若未来做 `gateway.base_path`，一次性实现并让客户端/健康检查/静态分流同步，而不是逐路由可配。

**批次 3（安全设置与契约清理，P1）**
- `local_bootstrap_enabled`：桌面回环默认 true 可用，远程/独立服务器默认 false；CLI `--allow-non-loopback` 时若配置仍为 true，启动必须拒绝或显式二次确认（当前仅靠来源 IP 检查）。参数迁移后变更需重启。
- 登录限流阈值迁移为受管设置并加上下限/上限；若决定保留常量，则在文档中明确“不可调”并从配置面删除（不要再留 env 假入口）。
- 删除/冻结 10 个路由 path env 与 `BIND_ADDR` env；保留协议常量，给旧部署一个迁移周期与显式弃用 warning。
- 统一重复常量（至少 gateway/store/client 的分页与媒体上限、`chiron.db` 文件名）到单一来源或 CI 校验；对副本保留“协议变更必须同步客户端”的注释与测试。

**批次 4（可观测与文档，P2）**
- 启动日志打印非敏感生效配置摘要（超时、body 上限、CORS 是否启用/允许来源数量、限流参数、路径是否配置），不打印路径中的用户目录之外敏感信息/密钥/完整 URL query。
- 帮助文档只列真实生效的显式环境变量（迁移后应只有引导用途，如配置文件路径/开发兜底），删除 22 个“看似可用”的网关变量说明；提供配置参考表和优先级表。

### 6.3 优先级与验收标准（摘要）

- 验收“最小化环境变量”：Windows 桌面全新安装，不设置任何环境变量即可启动网关、配置 Provider、完成 Agent 回合；只有用户主动选择 env 兜底时才读取 env。
- 验收“无静默失效”：任何暴露的配置键都必须有实际读取点/生效测试；未接线键不得出现在帮助/文档/配置 schema。
- 验收“配置一致性”：`GET /v1/models`、Provider 注册表、回合实际使用的 Provider 与 `credential_ref` 状态一致；配置项变更要么立即生效并有测试，要么明确返回“需重启”。
- 验收“安全默认”：远程/非回环默认关闭本地免口令引导；限流不能被设为关闭/0；秘密不出现在日志、DB 明文、错误响应、帮助文本和 UI 的密钥字段。

## 7. Top 10（P0/P1）

| 排名 | 优先级 | 问题 | 证据 | 影响 | 建议动作 |
|---:|---|---|---|---|---|
| 1 | **P0** | 20/22 个网关环境变量在 CLI 静默无效；`Config::from_env` 没有生产调用者，CLI 只手动接 2 个 helper；桌面同样复制默认构造 | `cli/server.rs:276-283`、`config.rs:550-552`；桌面旁证 `runtime.rs:270-277`；CLI 帮助 `args.rs:177-182` | 运维以为设置了 CORS/超时/限流/本地引导开关，生产实际仍是默认；30 分钟排障、错误安全假设、无法配置 | 单一配置解析入口 + 生效测试；未接线的 env 删除/警告；迁移到配置文件/后台设置 |
| 2 | **P0** | Agent 仍被 env 卡住：数据库默认 Provider 即使配置好也不能在无 `CHIRON_OPENAI_API_KEY`+`MODEL` 时启用；`GET /v1/models` 与回合实际 Provider 不同源 | `provider.rs:116-131`、`server.rs:295-345`、`agent.rs:654,695-713`、`models.rs:176-188` | 零 env 桌面无法使用 Agent；后台 Provider 管理看似可用实际不生效；配置源分裂 | 解耦 Agent 启用与 Provider 解析；从注册表/secret 构造每回合 Provider；统一 `/v1/models` 与实际解析视图 |
| 3 | **P0** | 秘密只有环境变量/`apiKeyEnv` 路径；无 Windows 凭据存储接入，名字可任意、值不可审计/轮换 | `provider_registry.rs:58-69`；`cli/provider.rs:12,102-104`；`store/src/models.rs:27` | Windows 普通用户无法安全保存 API key；密钥可能被错误写进启动脚本/环境；无轮换审计 | 引入 `credential_ref` 与 OS 凭据存储；env 仅兜底；保持脱敏与“永不落日志/响应”测试；规划 DPAPI/KMS 风险 |
| 4 | **P0** | 安全开关不可控：`CHIRON_GATEWAY_LOCAL_BOOTSTRAP=false` 在 CLI/桌面均被忽略；限流参数也无法调整/明确展示当前生效值 | `config.rs:162,427,644-660`、`router.rs:855-857,902-945`、`cli/server.rs:276-283` | 运维无法关闭本机免口令引导（虽还有来源回环闸门）；多用户/非回环部署安全边界缺少显式配置；限流阈值无法适配 | 安全设置进受管配置/后台，远程默认 false，设置需重启并有审计；`--allow-non-loopback` 与本地引导联动校验；阈值硬边界 |
| 5 | **P1** | 运行时运维参数不可调：回合 300s、请求 15s、body 64 KiB、SSE 心跳 15s、探活 10s 都只在默认值；长回合会被取消，无法按部署调整 | `config.rs:29-57,106-108`、`router.rs:326-377`、`agent.rs:823`、`models.rs:223` | 长时 Agent 任务超过 5 分钟直接取消；大消息/慢环境请求 413/超时；SSE 代理保活无法适配；运维无配置入口 | `gateway.runtime.*` 启动配置/后台设置（重启生效）；新增边界与 `message_content_max <= max_body` 校验；提供生效值展示 |
| 6 | **P1** | CORS 来源配置在 CLI 上静默无效，跨源 Web 部署无法实际启用；允许的方法/头是固定契约 | `config.rs:131,604-606`、`router.rs:194,411-413,453-487`、`cli/server.rs:276-283` | 反代/独立前端、企业 Web 集成会因浏览器 CORS 失败，且调 env 不生效造成误判 | 配置来源迁移并测试预检/实际响应；保留允许方法/头常量；来源列表严格校验；明确桌面默认不启用 CORS |
| 7 | **P1** | 路由路径半可配且与 CLI 静态托管/健康检查硬编码冲突；无冲突校验 | `config.rs:79-101`、`router.rs:135-205`、`cli/web.rs:38-40,140-147`、`health.rs:72-76` | 未来若接通 path env，改前缀会让静态层/health 找不到 API；当前则形成“声称可配但无效”的契约债务 | 冻结路由为常量，退休 10 个 path env；只考虑单一 `gateway.base_path` + 客户端同步；如保留路径可配，必须做完整校验与端到端分流测试 |
| 8 | **P1** | 无生产接线测试：`config.rs` 单测只测 `from_lookup`；CLI 集成测试用注入 `AgentMode`，不验证真实 env 消费；没有“无 env 启动”验收 | `config.rs:866-1061`、`cli/tests/serve.rs`（注入 `agent_mode_from_lookup`）、`cli/tests/cli.rs` | 配置回归（如删 helper、改默认）无法被 CI 发现；本次 20 个 no-op 就是这样漏出的 | 加真实二进制/库装配级集成测试：env 生效矩阵、默认无 env 启动、无效值 fail-fast、无 secret 泄漏；将生效配置打印/快照纳入测试 |
| 9 | **P1** | Provider 超时/高级 HTTP 参数表面不一致：CLI 无任何覆盖，桌面用专属 env；默认值藏在 engine，网关无 Provider 级高级配置 | 旁证 `desktop/src/agent.rs:27-31,148-163`、`cli/provider.rs:50-56`、`engine/src/config.rs:319-331`、`openai.rs:124-127` | 同一 Provider 在 CLI 与桌面行为不同；慢上游/长响应无法按桌面用户/部署调优；生产问题只能改代码重编译 | Provider 级 `timeouts` 设置（有界、下次构造生效），CLI/桌面/Gateway 共用默认常量；移除桌面专属 env 或标为兼容回退 |
| 10 | **P1** | 配置不可见/不可审计 + 重复默认值：无生效配置查询接口/启动日志不含关键参数；8080/8000、20/100、512 KiB、`chiron.db`、OpenAI 默认 URL 多处复制 | `router.rs:197-330`（无 settings 路由）、`cli/server.rs:377-386`、`cli/health.rs:17`、`desktop/src/config.rs:21`、`desktop/runtime.rs:18`、`client/src/media.rs:21-29`、`store/src/media.rs:47`、`store/src/audit.rs:38-55` | 故障时无法确认实际生效值；修改一个副本后前后端/CLI/桌面行为漂移；文档与实现不一致 | 增加只读生效配置摘要（脱敏、含来源/是否需重启）；统一重复常量的单一来源或 CI 校验；清理 CLI 帮助与文档中的假入口 |

## 8. 关键证据与待确认事项

### 8.1 可复现的只读检查

```text
# 分支/快照
git rev-parse --abbrev-ref HEAD           # gpui-kit
git rev-parse --short=12 HEAD             # 1068f377e088

# 声明了 25 个 CHIRON_* env（22 gateway + 3 cli）
Select-String -Path rust/crates/chiron-gateway/src/config.rs,rust/crates/chiron-cli/src/provider.rs -Pattern '^pub const ENV_[A-Z0-9_]+: &str = "CHIRON_[A-Z0-9_]+"'
# => 25 matches（CHIRON_GATEWAY_* 22 + CHIRON_OPENAI_* 3）

# from_env 无生产调用者（仅定义/单测）
git grep -n -E 'from_env\(|Config::from_env|with_market_index_from_env|with_media_root_from_env' -- rust/crates
# 生产调用仅 cli/server.rs:280-282 的两个 helper；desktop/runtime.rs:274-276 同样；

# CLI 构造 Config 只传 bind + 两个 helper
# rust/crates/chiron-cli/src/server.rs:276-283

# 每回合 Provider 解析与 env gating
# rust/crates/chiron-gateway/src/agent.rs:654,695-713
# rust/crates/chiron-cli/src/provider.rs:116-131
# rust/crates/chiron-gateway/src/models.rs:176-188
```

未运行 `cargo`（按要求把全量验证留给根代理），因此报告是静态代码与调用图结论；未读取任何真实 `.env`/凭据值。

### 8.2 待产品/平台确认

1. **哪些“运维可调”真的需要进入产品？** 对 Windows 本地单用户桌面，回合超时、请求体上限、限流参数、CORS 大多可以是常量；若目标是单一桌面 App，最小方案是**删除这些 env + 保留安全常量 + 只在 UI 暴露 Provider/工作区/媒体/Market 路径**，而不是把 22 个变量全部搬进设置页。需要产品确认“独立可部署服务器/多用户网关”是否仍是目标；若是，`gateway.runtime.*` 与 `gateway.security.*` 才需要后台/配置文件。
2. **配置持久化归属**：启动项（data dir、bind、日志级别）应留桌面本地配置/CLI 参数；运行项是进现有 `settings` 表还是新建表/文件，需架构决策与迁移评审。本报告只给命名空间与风险，不假定已有存储。
3. **密钥后端**：Windows 桌面选 DPAPI 还是凭据管理器、是否引入 KMS、是否支持 keyless/本地上游；服务器/CI 的 env 兜底范围。需要安全/合规确认，且必须保留精确脱敏与禁止明文落库。
4. **路由前缀需求**：是否有白标/反代固定前缀需求。若无，10 个 path env 直接退休；若有，应做单一全局前缀与客户端版本化，不做 10 个独立路径。
5. **桌面对等项**：本次只审 gateway/CLI；桌面还读 `CHIRON_OPENAI_*_TIMEOUT_SECS`、`CHIRON_WORKSPACE_ROOT`、`CHIRON_DATA_DIR`、`CHIRON_API_BASE_URL` 等（旁证 `desktop/src/config.rs:13-24`、`desktop/src/agent.rs:21-31`、`desktop/src/runtime.rs:280-336`）。建议由桌面审计代理合并统计；不要把本报告的 25 当作全产品环境变量总数。
6. **没有在 gateway/CLI 找到更新器或远程连接配置面**；本次结论不覆盖更新/远程连接子系统，也不对其安全性作判断。

---

**一句话结论**：当前问题不是“网关缺少可配置项”，而是**网关已经声明了 22 个配置变量、生产进程却基本不读，且真正关键的 Provider/秘密仍被 env 卡住**。优先做“单一生效配置 + Provider/秘密解耦”，再按“协议常量不动、运维项进受管配置、重启语义显式化”的顺序收敛；否则把其余变量直接接上 env，只会把静默失效换成更隐蔽的前后端/静态层不一致。
