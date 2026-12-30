# chiron-client 配置、硬编码与环境变量审计

- 仓库：`D:\desket\compare\chiron`，分支 `gpui-kit`，HEAD `5d8c655`（快照 2026-12-30）
- 范围：`rust/crates/chiron-client/src/**`（18 个文件，13,427 行）、`rust/crates/chiron-client/tests/**`（20 个文件，12,809 行）、`rust/crates/chiron-client/Cargo.toml`。为核对“与 gateway / store / UI 重复的限额与默认值”，旁证读取了 `chiron-contract`、`chiron-gateway`、`chiron-store`、`chiron-ui`、`chiron-web`、`chiron-desktop` 的少量接线点；不对这些 crate 下完整结论，旧栈不在范围。
- 方法：只读代码搜索与阅读；未运行 `cargo`/测试、未启动浏览器/CUA、未读取或输出任何 `.env`/凭据文件、未修改任何代码或既有文档/CI/Cargo、未 commit。本报告是本次唯一新增文件。
- 计数口径：运行时环境变量只统计客户端生产源码中显式 `std::env`/`env!`/`option_env!`/`CARGO_*`；Cargo 标准元数据、测试夹具、fixture 的假 env 名单独注明。硬编码项按“可运营配置/常量来源”一条一项计；同值跨文件重复见 §4。
- 说明：工作树在审计开始前已有未提交修改（`tests/models.rs` 等），本报告只读当前内容，不把这些改动视为本次改动，也未触碰。

## 0. 摘要

1. **客户端生产源码没有任何运行时环境变量读取，也没有 `build.rs`、`[features]` 或 `dotenv`。** 唯一的 `env!` 是编译期 `env!("CARGO_PKG_VERSION")`，用于 native 的 `User-Agent`（`http.rs:85`）；`CHIRON_GATEWAY_MARKET_INDEX` 只出现在文档注释（`market.rs:3-4`），`CHIRON_TEST_PROVIDER_KEY` 只是测试夹具的 Provider `apiKeyEnv` 字符串（`tests/models.rs:499,509,588,648`）。从“环境变量最小化”看，`chiron-client` 本身已经是 0 运行时 env，问题不在 env 太多，而在**缺少统一的配置接入对象、传输策略全部写死在代码里、限额与常量在多个 crate 各存一份**。
2. **P0：`run_turn`/`run_agent` 复用了 30 秒的通用请求超时，而网关允许 300 秒的 Agent 回合。** `DEFAULT_REQUEST_TIMEOUT = 30s`（`config.rs:10`）被所有有限请求共用（`http.rs:131`、`wasm.rs:159`）；`run_turn` 是阻塞到终态的请求（`lib.rs:26-32`、`http.rs:1254-1266`）。网关默认 `DEFAULT_TURN_TIMEOUT_SECS = 300`（`chiron-gateway/src/config.rs:43-50`），Web 入口只调用 `ClientConfig::new(origin)`，没有覆盖（`chiron-web/src/lib.rs:147-158`）；桌面默认也是 30 秒（`chiron-desktop/src/config.rs:22`）。超过 30 秒的回合会被客户端先中止，而服务端仍可能运行到 300 秒并继续落库/产生消息。
3. **P1：`ClientConfig` 是唯一配置表面，但 5 个字段全部在构造时固定，没有 headers、没有 per-request 选项、没有热更新入口。** 字段只有 `base_url`、`request_timeout`、`connect_timeout`、`max_response_bytes`、`sse_reconnect_delay`（`config.rs:24-31`）；`HttpChironClient` 持有私有 `ClientConfig`（`http.rs:63-67`、`wasm.rs:99-102`），没有任何 setter。超时、上限、SSE 重连、默认 header、用户显示偏好、连接切换只能靠重建 transport 或改调用方代码。
4. **P1：SSE 只有“clean EOF 后固定 500ms 重连”这一种恢复策略。** 读错误/重连失败直接结束流（`native_sse.rs:168-195`、`wasm.rs:1887-1917`）；固定延迟、无指数退避/抖动/最大次数（`config.rs:16`、`native_sse.rs:176`、`wasm.rs:1895`）；服务端 `retry:` 字段被忽略（`sse.rs:114-140`；测试甚至放了 `retry: 10`，`tests/sse.rs:207`）；SSE 握手后没有 idle/heartbeat 超时（`native_sse.rs:25-36`、`wasm.rs:1713-1735,1813`），而网关默认 15 秒心跳（`chiron-gateway/src/config.rs:52-57`）。
5. **P1：同一个 8 MiB `max_response_bytes` 同时用于成功响应、错误体、SSE 事件。**（`config.rs:13-14`、`http.rs:203,224`、`wasm.rs:165,175,1875`、`native_sse.rs:156`）错误体也会先读最多 8 MiB 再截断成 240 字符；SSE 单事件 8 MiB 也过大。三者应拆分上限，同时保留安全硬上限。
6. **P1：token 只存在于内存，没有持久化、没有 storage key、没有 localStorage/sessionStorage。** `AuthState` 是 `Arc<RwLock<Option<Token>>>`（`protocol.rs:154-262`），两端都在构造时 `AuthState::new()`（`http.rs:99`、`wasm.rs:122`）。现状安全（token 不进 URL/存储），但 Web 刷新/桌面重启后需要重新 bootstrap 或登录（本地模式可自动 bootstrap，远程模式需重新认证），也意味着将来加“记住登录”时很容易被随手写成 localStorage；应先设计 `TokenStore` 注入。
7. **P1：客户端接受任意 `http://` base URL，不区分回环与非回环，也没有 `allow_insecure` 策略。** `validate_base_url` 只检查 http/https、host、无 userinfo/query/fragment（`config.rs:149-194`）。当前 Web 同源/桌面回环不触发，但远程入口一旦开放，`http://remote` 会让 Bearer 明文出网；客户端应消费统一的 `connection.api_url` + `connection.allow_insecure`，默认拒绝非回环明文，且永不关闭 TLS 校验。
8. **P1：限额/默认值跨 crate 重复，客户端只复制了其中一部分。** 48 KiB 消息、512 KiB 媒体、主题/语言默认值、Provider kind/名称/模型/凭据 env 名、密码策略、会话标题、通知 kind 等分别散在 `chiron-client`、`chiron-gateway`、`chiron-store`、`chiron-ui`；有的客户端重复校验（48 KiB、512 KiB），有的只定义常量不校验（memory/skills/knowledge 等），有的完全不校验（`send_message` 的 48 KiB、Provider name/models/env、会话标题、密码）。应把“字段/协议限额”收进 `chiron-contract`，服务端仍是权威；把“部署可调上限”放到统一配置或服务端能力，而不是再复制常量或 env。
9. **计数：** 硬编码项表 43 项：**P0 1 / P1 11 / P2 31**；生产运行时环境变量 **0**；编译期 Cargo env **1**；`build.rs` **0**；`[features]` **0**；token/localStorage/sessionStorage key **0**；`ClientConfig` 字段 **5**，可热更新字段 **0**；自定义 header 入口 **0**；SSE idle timeout **0**；有限请求自动重试 **0**；并发上限 **0**。
10. **结论：** 不建议给客户端新增任何环境变量。客户端应保持“读不到 env、只接收宿主解析好的配置”；把超时/上限/SSE 策略做成有边界的可配置项，把协议/安全/设计常量继续留在编译期，把字段限额与枚举迁到共享 contract；远程连接、API URL、允许不安全连接、CUA 授权、更新来源均不应塞进 `ClientConfig` 的 env 或自由 JSON，而应按“L0 编译期 / L1 部署配置 / L2 服务端策略 / L3 用户偏好 / L4 本地授权”分层消费。

## 1. 范围、方法与证据强度

- 扫描文件：`chiron-client/src` 18 个、`tests` 20 个、`Cargo.toml` 1 个；测试代码与夹具单独标注，不计为生产配置。
- 生产代码检索结论：`chiron-client/src` 中 `std::env`、`option_env!`、`dotenv` 均无；`env!` 仅 `http.rs:85` 的 `CARGO_PKG_VERSION`；无 `build.rs`、无 `[features]`（`Cargo.toml` 仅 dependencies/target 分区）。
- 测试检索：只有 `std::env::temp_dir` 用于临时目录（admin/agents/knowledge/market/media/memory/notifications/preferences_rename/profile/skills/usage/workspace 等测试），以及 `CHIRON_TEST_PROVIDER_KEY` 作为 provider 记录的假 env 名；没有测试读取真实 `CHIRON_*` 值。
- 证据强度：静态阅读；未运行 `cargo test`、未做浏览器/桌面实测。行号按当前工作树；动态行为（尤其 P0 的 30s 中止）依据代码语义（reqwest 总超时 / `AbortController`）和网关配置默认值，未做运行复现。

## 2. 配置/环境清单

### 2.1 环境变量与构建注入

| 项 | 位置 | 结论 |
|---|---|---|
| 生产源码运行时 env | `chiron-client/src/**` | **0**；无 `std::env` / `option_env!` / `dotenv` |
| 编译期 Cargo env | `http.rs:85` | **1**：`env!("CARGO_PKG_VERSION")`，仅 native `User-Agent`；不是运行时配置 |
| 服务端 env 名称出现在文档里 | `market.rs:3-4` | `CHIRON_GATEWAY_MARKET_INDEX` 是网关的部署 env；客户端只说明该路径，**不读取** |
| 测试 fake env 名 | `tests/models.rs:499,509,588,648` | `CHIRON_TEST_PROVIDER_KEY` 是夹具的 `apiKeyEnv` 字段值，不是客户端读取的 env |
| 临时目录 | 多个 `tests/*.rs` | `std::env::temp_dir()` 只用于测试；不是配置 |
| `build.rs` | crate 根 | **0**；未发现构建脚本注入 |
| `[features]` | `Cargo.toml` | **0**；没有业务 feature flag |
| Cargo 元数据 | `Cargo.toml` | `version.workspace = true`；reqwest 0.12（`default-features = false`、`rustls-tls-native-roots`）；tokio `time`；wasm `js-sys`/`wasm-bindgen`/`web-sys` 显式 feature；无环境变量注入 |

### 2.2 `ClientConfig` 字段与校验

| 字段 | 默认值 | 校验 | 可变性 | 说明 |
|---|---|---|---|---|
| `base_url` | 无默认，构造必填 | 仅 `http`/`https`；必须有 host；拒绝 userinfo、query、fragment；非根路径保留；尾部 `/` 规范化去掉 | 构造时固定 | `config.rs:39-47,137-146,149-194`；不校验回环/非回环，见 P11 |
| `request_timeout` | 30s | 非零 | 构造时固定 | `config.rs:10,49-61`；覆盖连接、发送、读完整响应体；**也覆盖 `run_turn`/`run_agent`**，见 T01 |
| `connect_timeout` | 10s | 非零 | 构造时固定 | `config.rs:12,68-76`；native 生效；wasm 接受但不应用（`wasm.rs:95-96`） |
| `max_response_bytes` | 8 MiB | 非零 | 构造时固定 | `config.rs:14,81-89`；成功体、错误体、SSE 事件共用（T03） |
| `sse_reconnect_delay` | 500ms | 非零 | 构造时固定 | `config.rs:16,94-102`；仅 clean EOF 重连，固定延迟（S01/T04） |
| headers / user-agent | 无字段 | 无 | — | 固定为 `Accept`/`Content-Type`/`Authorization`；native UA 固定，wasm 无自定义 UA（T05/T06/T07） |

### 2.3 传输与协议行为清单

| 行为 | 当前实现 | 证据 |
|---|---|---|
| 认证 | 内存 `AuthState`；`Authorization: Bearer`；token 不进 URL；401 只清除本次请求使用的 token；logout 先清本地再请求 | `protocol.rs:143-145,154-262,248-255`；`http.rs:134-141,280-292` |
| token 存储 | 仅进程/页面内存；无 `TokenStore`、无持久化、无 localStorage/sessionStorage key | `protocol.rs:154-158`；`http.rs:99`；`wasm.rs:122` |
| native headers | `Accept: application/json`；有 body 时 `Content-Type: application/json`；`Authorization`；SSE 另加 `Cache-Control: no-cache`、重连加 `Last-Event-ID`；`User-Agent: chiron-client/<version>` | `http.rs:85,132,143`；`native_sse.rs:58-66` |
| wasm headers | 同上的 `accept`/`content-type`/`authorization`；SSE 的 `cache-control`/`last-event-id`；**无自定义 UA/版本头** | `wasm.rs:1368-1400,1755-1760` |
| 传输安全 | native：`redirect(none)`、`no_proxy()`；wasm：`mode=cors`、`credentials=omit`、`cache=no-store`、`redirect=manual` + 响应类型检查 | `http.rs:86-88`；`wasm.rs:1416-1428,1565-1590` |
| 有限请求超时 | native reqwest 总超时；wasm `AbortController` 总超时；二者都使用 `request_timeout` | `http.rs:131`；`wasm.rs:159,1438-1491` |
| SSE 握手超时 | 使用 `request_timeout`；native `tokio::time::timeout`；wasm controller 超时；握手成功后 native 不再设超时、wasm disarm | `native_sse.rs:77-91`；`wasm.rs:1766-1781,1813` |
| SSE 流 idle/心跳 | 无 idle/read timeout；不消费/不生成心跳；依赖服务端心跳但客户端不设超时 | `native_sse.rs:25-36`；`wasm.rs:1713-1735`；网关心跳 `chiron-gateway/src/config.rs:52-57` |
| SSE 重连 | 仅服务端正常 EOF；固定 `sse_reconnect_delay`；带 `Last-Event-ID`；读错误或重连失败即结束流；无退避/抖动/最大次数；忽略 `retry:` | `native_sse.rs:168-195`；`wasm.rs:1887-1917`；`sse.rs:114-140` |
| 响应/错误体上限 | 8 MiB；先看 `Content-Length` 再按实际字节累计；超限返回 `ResponseTooLarge { limit }`；错误体读取失败则丢弃错误文本 | `http.rs:202-228,1326-1345`；`wasm.rs:165-183,1657-1703` |
| 请求体上限 | 无传输层通用上限；只有 per-API 本地校验（run_agent 48 KiB、media 512 KiB/base64、knowledge/skills/agents 等），部分 API 只有服务端校验 | `protocol.rs:835-841,1108-1184`；见 A11 |
| 有限请求重试/并发 | 无自动重试、无 429/`Retry-After` 处理、无并发上限/队列；`AuthState` 只用锁保护 token | 全 crate 检索；`protocol.rs:154-158` |
| 分页默认 | Query `Default`：20（agents/media/memory/skills/knowledge/market）、50（admin users/audit）；offset 0；不 clamp 调用方传入的 limit | 各模块 `Default` 实现；见 A09 |
| 时间格式 | 响应同时接受 RFC 3339 字符串与 Unix 毫秒；输出 `MessageSummary`/`SessionSummary` 用毫秒；缺失时间戳为 0；自实现 RFC 3339 解析 | `protocol.rs:1539-1586,1573-1586,2782-2856` |
| envelope / 字段兼容 | 同时接受 `{success,data}` 包络与裸对象；同时接受 snake_case/camelCase 别名、`items`/`sessions`/`messages` 分页形状 | `protocol.rs:1539-1667,1731-1806,2710-2731` |
| Web base URL | 不在 `chiron-client` 内推导；`chiron-web` 用 `window.location.origin()` 构造 `ClientConfig::new`，失败退静态壳 | 旁证 `chiron-web/src/lib.rs:49-51,123-175` |

### 2.4 客户端构造入口（旁证，影响 §6 建议）

- Web：`location.origin()` → `ClientConfig::new(origin)` → `HttpChironClient::new`（`chiron-web/src/lib.rs:147-158`）；没有超时/上限覆盖，也没有独立 API 源入口。该问题已由 `reports/config-audit/ui-core.md` 的 B1/R9 记录；client 侧只提供严格 URL 校验，不读取 env。
- 桌面：`ServiceInfo::base_url()`（内嵌网关临时回环地址）+ `request_timeout_secs`（默认 30，范围 1..600）构造 `ClientConfig`（`chiron-desktop/src/main.rs:137,223-228`；`chiron-desktop/src/config.rs:22-24`）。桌面的 `api_base_url`/`CHIRON_API_BASE_URL` 当前不被 `main` 消费，详见 `reports/config-audit/desktop-platform.md`；不要把该字段当作 client 已支持的远程配置。
- UI：只拿 `Arc<dyn ChironClient>`，没有统一配置对象；连接、超时、headers 只能从构造层注入（旁证 `chiron-ui/src/shell.rs`、`shell/page_host.rs`）。

## 3. 硬编码项表

优先级口径：**P0** = 默认生产配置下会破坏核心流程或造成安全/数据风险，发布前必须处理；**P1** = 安全、可靠性或可运营性的明显缺口，下一轮配置治理优先；**P2** = 清理、一致性、可维护性，排期处理。目标列中“保留”= 继续编译期常量；“共享 contract”= 迁入 `chiron-contract` 保持编译期但单源；“部署配置”= L1 本地配置文件/管理接口，不读 env；“服务端下发”= 未来带版本的 `/v1/meta` 或等价能力契约，当前不存在。

| ID | 文件:行 | 当前值 | 目标来源或键 | 优先级 | 备注 |
|---|---|---|---|---|---|
| T01 | `config.rs:10`；`http.rs:131`；`wasm.rs:159` | `DEFAULT_REQUEST_TIMEOUT = 30s`；所有有限请求共用，含阻塞的 `run_turn`/`run_agent` | 部署配置 `ui.connection.request_timeout_ms` + 独立 `turn_timeout_ms`（或 `long_request_timeout_ms`）；SSE 握手另设 | **P0** | `run_turn` 阻塞到终态（`lib.rs:26-32`）；网关默认 `DEFAULT_TURN_TIMEOUT_SECS=300`（`chiron-gateway/src/config.rs:43-50`）；Web 无覆盖（`chiron-web/src/lib.rs:147-158`），长回合会在 30s 被客户端中止而服务端继续运行 |
| T02 | `config.rs:12`；`http.rs:86`；`wasm.rs:95-96` | `DEFAULT_CONNECT_TIMEOUT = 10s`；native 生效，wasm 接受但不应用 | 部署配置 `ui.connection.connect_timeout_ms`；wasm 不暴露或显式标注忽略 | P2 | 文档已说明；统一配置层不要把它当作跨平台保证；建议同时设上限（如 ≤2min，具体值待产品确认） |
| T03 | `config.rs:13-14`；`http.rs:203,224`；`wasm.rs:165,175,1875`；`native_sse.rs:156` | `DEFAULT_MAX_RESPONSE_BYTES = 8MiB`，成功响应、错误体、SSE 事件共用 | 拆分 `max_response_bytes`、`max_error_bytes`、`max_sse_event_bytes`；保留硬上限，运营值由部署配置/服务端能力下发 | P1 | 错误体也读 8MiB 后才截断到 240 字符；SSE 单事件 8MiB 过大；建议错误体 ≤64KiB、SSE 事件按协议单独设上限（示例值待确认） |
| T04 | `config.rs:16`；`native_sse.rs:176`；`wasm.rs:1895` | `DEFAULT_SSE_RECONNECT_DELAY = 500ms`，固定延迟 | 部署配置 `ui.connection.sse_reconnect_ms` 或服务端 `retry:`；加入退避、抖动、最大次数、最小/最大边界 | P1 | 只有 clean EOF 重连；无抖动会导致重连风暴；与 S01/S03 一起设计 |
| T05 | `config.rs:24-31,39-47`；`http.rs:63-67,103-110`；`wasm.rs:99-102,126-132` | `ClientConfig` 5 字段，全部构造时固定；无 headers、无 per-request 选项、无热更新 | 解析后的 `TransportSettings`：端点不可变 + 策略可热/可按请求；headers 走受控 allowlist；保留校验 | P1 | 现在只能重建 `HttpChironClient`；UI 没有配置对象；`with_request_timeout` 只拒零、不设上限，wasm 侧把超大定时器截到 `i32::MAX`（`wasm.rs:1434-1436`），统一配置层必须给上下界 |
| T06 | `http.rs:85` | `User-Agent: chiron-client/{CARGO_PKG_VERSION}`（编译期） | 保留；如需服务端诊断，增加受控 `X-Chiron-Client-Version`（native+wasm） | P2 | wasm 由浏览器控制 UA，`request_headers` 无版本头（`wasm.rs:1368-1400`）；两端可观测性不一致 |
| T07 | `http.rs:132,143`；`wasm.rs:1380,1384`；`native_sse.rs:61-62`；`wasm.rs:1755,1760` | `Accept`/`Content-Type`/`Authorization`/`Cache-Control`/`Last-Event-ID` 字面量两端重复 | 提取共享常量（`protocol.rs` 或 contract）；值本身保留为协议不变量 | P2 | 目前值一致，但新增/修改 header 要改两处；与 P08 一起做 |
| T08 | `http.rs:86-88`；`wasm.rs:1416-1428` | native：connect timeout、redirect none、no_proxy；wasm：mode cors、credentials omit、cache no-store、redirect manual | 保留为安全默认；企业代理/独立 API 源走显式部署配置，不读 env | P2 | `no_proxy` 是企业部署的可用性取舍；不得用环境变量偷偷改；wasm 的 CORS/credentials 策略不可降级 |
| S01 | `native_sse.rs:168-195`；`wasm.rs:1887-1917` | 仅 clean EOF 重连；读错误/重连失败返回 `Err` 并结束流 | SSE 重试策略（可配置但受 L0 上限约束）：瞬时错误有界重试、带 `Last-Event-ID`、最终显式失败 | P1 | SSE 订阅只读，可安全重试；不要让副作用操作自动重试；UI 目前读失败只停止增量、仍等 `run_turn`（`chiron-ui/src/chat.rs:2564-2589`） |
| S02 | `native_sse.rs:25-36`；`wasm.rs:1713-1735,1813` | SSE 握手后无 idle/read timeout；wasm 握手成功后 disarm；native `chunk().await` 无超时 | 部署配置 `ui.connection.sse_idle_timeout_ms`；服务端 `/v1/meta` 下发 heartbeat 间隔；默认 ≥ 3× heartbeat | P1 | 网关默认每 15s 心跳（`chiron-gateway/src/config.rs:52-57`）；客户端不读心跳/不设 idle，连接假死时无法发现；与 S03 一起设计 |
| S03 | `sse.rs:114-140`；`tests/sse.rs:207` | 解析器只处理 `event`/`data`/`id`；`retry:` 被忽略；重连用固定 500ms | 解析并遵守服务端 `retry:`，再叠加本地最小/最大/退避/抖动；服务端可下发但客户端有最终上限 | P1 | SSE 规范行为；当前测试显式放入 `retry: 10` 但不断言其生效；不能只信服务端无限大/无限小 |
| S04 | `native_sse.rs:77-91`；`wasm.rs:1766-1781` | SSE 握手使用 `request_timeout`（默认 30s） | 独立 `sse_handshake_timeout_ms`；默认与普通请求一致或更短，可配置 | P2 | 握手失败与流读取失败分类应保持；不要让流 idle timeout 替代握手超时 |
| S05 | `native_sse.rs:113-213`；`wasm.rs:1837-1933` | 两份近乎相同的 `SseState`/`next_event` 状态机；差异只在 sleep/连接类型 | 提取传输无关的 SSE 状态机，由 native/wasm 注入 open/sleep/read | P2 | native/wasm 漂移的最大单点；与 §4.2 的“单 `ChironClient` + `Transport` trait”一起做 |
| P01 | `protocol.rs:154-262`；`http.rs:99`；`wasm.rs:122` | token 只在内存 `AuthState(Arc<RwLock<Option<Token>>>)`；无持久化、无 storage key、无 localStorage/sessionStorage | 注入 `TokenStore`（桌面 DPAPI、wasm 内存；Web 如需跨刷新优先同源 httpOnly cookie，禁止 localStorage）；key 用完整规范化 base URL 的哈希 | P1 | 现状安全（无 URL/无持久化），但 Web 刷新/桌面重启后需重新 bootstrap 或登录（本地可自动 bootstrap，远程需重新认证）；切换 URL 必须清 token；参见 `reports/production-remote-cua-design.md` §116 |
| P02 | `protocol.rs:1817-1838`；`client.rs:42-59` | 主题 `chiron-light`/`chiron-dark`，默认 `chiron-dark`；语言 `zh-CN`/`en-US`/`ar`，默认 `zh-CN`；缺失/未知回落默认 | 共享 contract 常量 + 服务端偏好默认；客户端保留安全回退但不再各自维护一份 | P1 | 与 gateway/store/UI 共 3-4 份；`tests/preferences_rename.rs:104-111` 用断言维持一致，说明漂移风险真实存在；默认值属于产品/服务端默认，不应做 env |
| P03 | `protocol.rs:928-937`；`protocol.rs:1108-1124`；`agents.rs:42-47` | `run_agent` 本地校验 48KiB；`send_message` 只序列化，无 48KiB 本地校验；`AGENT_RUN_MESSAGE_MAX_BYTES=48KiB` | 共享 contract `MESSAGE_CONTENT_MAX_BYTES=48KiB`；`send_message` 与 `run_agent` 都用它做本地 UX 校验，服务端仍是权威 | P1 | gateway `MESSAGE_CONTENT_MAX_BYTES`（`chiron-gateway/src/config.rs:31-35`）；UI agents 用 client 常量（`chiron-ui/src/pages/agents.rs:451-456`）；普通消息超限目前要等服务端 400；不要把它做成 env |
| P04 | `protocol.rs:1126-1184`；`media.rs:20-37` | 媒体 512KiB、base64 上限、5 种类型、文件名 255；客户端本地拒绝 | 共享 contract 常量；若媒体限额需按部署调整，服务端 `/v1/meta`/capabilities 下发，客户端取 min(本地硬上限, 服务端值) | P1 | gateway/store `MEDIA_MAX_BYTES` 同为 512KiB（`chiron-store/src/media.rs:39-53`）；gateway 上传路由 body 上限约 707KiB（`chiron-gateway/src/media.rs:66-72`）；客户端硬编码会在服务端放宽时误拒 |
| P05 | `protocol.rs:856-874`；`client.rs:61-62` | `PROFILE_NAME_MAX_CHARS=128`，本地 trim + 长度校验 | 共享 contract 常量 | P2 | gateway 也校验；客户端重复仅为 UX；不要做 env |
| P06 | `protocol.rs:876-895`；`client.rs:84-97` | 密码只序列化，不做本地策略校验；gateway 8–128 字节 + 字符策略 | 保留“服务端权威”；共享 contract 常量/校验函数供 UI/gateway 使用，client 不复制策略 | P2 | 当前做得对的一处：客户端没有重复密码策略；UI `pages/profile.rs:85-87` 与 gateway `auth.rs:113-115` 重复；若未来客户端要提前提示，调用 contract 共享校验 |
| P07 | `protocol.rs:902-911` | 标题只序列化，不本地校验 200 字符 | 共享 contract 常量；client 可选做 UX 校验，服务端权威 | P2 | gateway `SESSION_TITLE_MAX_CHARS=200`（`chiron-gateway/src/config.rs:442`）；UI `chat.rs:575-576` 另有一份；与 P05/P06 同一类 |
| P08 | `protocol.rs:70-95` 及 `313-961` 内联数组；`plugins.rs:103-113` | 所有路径硬编码 `v1` 与端点段；部分端点有 const，部分内联 | 共享 contract/协议常量：`API_PREFIX`/版本 + 端点路径；保留为编译期协议，不做运行配置 | P2 | 现在 13 个 path const + 约 30 处内联；新增/改名要全 crate 搜；API 版本升级必须改客户端代码，不能靠配置混用 |
| P09 | `protocol.rs:100-120,143-145,248-255,1412-1432` | 错误消息截断 240 字符、错误码 64、token 前缀 15 个、Bearer 格式、401 只清当前 token、敏感 key 18 个 | 保留为安全常量；新增前缀/敏感 key 只做代码评审，不做配置 | P2 | 防泄漏最后一道；不要允许部署配置缩短/关闭；`chiron_` 前缀在 gateway `AUTH_TOKEN_PREFIX`（`config.rs:394`）与 client 脱敏表各一份，client 只用于脱敏、不用于验证，保留双份是合理的防御 |
| P10 | `protocol.rs:1906-1955`；`client.rs:258-259` | provider `effectiveSource` 字符串 `registry`/`environment`/`none`；`kind=openai_compatible` | 共享 contract 枚举/常量 | P2 | store `PROVIDER_KIND_OPENAI_COMPATIBLE`（`chiron-store/src/models.rs:21`）；客户端用字符串做一致性校验；不要做 env |
| P11 | `config.rs:149-194`；`http.rs:83-95`；`wasm.rs:118-124` | base URL 只校验 http/https、host、无 userinfo/query/fragment；不限制非回环 http，无 `allow_insecure` 概念 | 部署配置 `connection.api_url` + `connection.allow_insecure`（默认 false，仅当前 URL 显式确认）；客户端默认拒绝非回环明文 http，TLS 校验不可关；`ClientConfig` 增加策略字段或由宿主强制 | P1 | 现状 Web 同源/桌面回环不触发；但远程入口一旦开放，用户填 `http://remote` 会把 Bearer 明文发出去；本项在远程功能上线前必须落地（参见 `reports/production-remote-cua-design.md` §5.2、`reports/config-audit/ui-core.md` B1/R9） |
| P12 | `protocol.rs:1573-1586` | `created_at`/`updated_at` 缺失时 `wire_timestamp_to_millis(None)=0`（1970-01-01） | 保留兼容解析；可考虑 `Option<i64>` 或明确“未知”，至少不要让 UI 把 0 当真实时间 | P2 | 网关正常会发；这是宽容解析的静默默认，不是运行配置；与时间格式契约一起评估 |
| P13 | `protocol.rs:2782-2856` | 自实现 RFC3339 解析（秒/纳秒截断到毫秒，支持 Z/±HH:MM），客户端不依赖 chrono | 保留为协议解析实现 | P2 | 时间格式属于协议不变量；不要做成配置；`WireTimestamp` 同时接受毫秒整数（`protocol.rs:1553-1586`） |
| P14 | `protocol.rs:1186-1201,2752-2780`；`client.rs:532-542` | 审批决策 `approve`/`reject`/`edit`；回合终态 `completed`/`failed`/`cancelled`；通知 kind `turn_failed`/`turn_interrupted` | 共享 contract 枚举/常量；保留编译期 | P2 | store/gateway/UI 也各有字符串（如 `chiron-store/src/model.rs:198-207`）；客户端允许未知通知 kind 透传（`client.rs:537-542`），这是前向兼容，不要改成拒绝 |
| P15 | `protocol.rs:1539-1667,1731-1806,2710-2731` | 同时接受 gateway snake_case/RFC3339 与 contract camelCase/毫秒；`items`/`sessions`/`messages` 两种分页形状；可选 `success/data` 包络 | 保留为过渡兼容；待网关/契约收敛后删旧形状，不在客户端做运行配置 | P2 | 当前双栈并存的兼容层；每条路径都增加解析分支，长期应收敛；不要为了兼容把错误响应当成功 |
| A01 | `agents.rs:22-51` | Agent 名称 100、描述 1000、instructions 16KiB、model 200、tools 32/100、page 100/20、search 200/8、run message 48KiB、visibility private | 共享 contract 常量；服务端权威 | P2 | 与 store `agents.rs:34-52` 及 gateway/UI 重复；`tests/agents.rs:344` 断言 48KiB；除 48KiB（P03）外都是 P2 |
| A02 | `knowledge.rs:15-45` | 文档 32KiB、名称/标题 200、描述 1000、来源 300、标签 8/32、page 100/20、搜索 200/8、snippet 240、格式 markdown/text | 共享 contract 常量 | P2 | 与 store `knowledge.rs:32-58` 重复；客户端响应校验也使用这些常量；服务端权威 |
| A03 | `market.rs:14-37` | page 20/100、搜索 200、id 64、名称 64、描述 280、版本 32、标签 8/32、instructions 16KiB、sha256 前缀/64 | 共享 contract 常量 | P2 | 与 gateway `market.rs:82-108` 重复；checksum 校验是协议/安全逻辑，保留 |
| A04 | `memory.rs:14-23` | page 20/100、内容 4000、标签 16/48 | 共享 contract 常量 | P2 | 与 store `memory.rs:29-43` 重复；客户端目前只定义常量，部分校验由服务端/UI 做 |
| A05 | `skills.rs:14-38` | 名称 64、描述 280、instructions 16KiB、来源 64、标签 8/32、page 100/20、搜索 200/8、启用上限 8、来源 manual | 共享 contract 常量 | P2 | 与 store `skills.rs:30-52` 重复；`SKILL_MAX_ENABLED` 是业务限额，服务端权威 |
| A06 | `admin.rs:17-47` | users/audit page 50/100、搜索 100、角色 owner/admin/member/readonly、legacy user | 共享 contract 常量/枚举 | P2 | gateway `admin.rs:58-73` 复用 store 常量；角色值是协议/权限枚举，保留编译期 |
| A07 | `workspace.rs:11-18` | tree 默认 depth 1/limit 100，最大 depth 3/limit 500 | 共享 contract 常量 | P2 | gateway/engine 有对应限制；深度/条数是查询参数，默认值可服务端下发，最大值是协议不变量 |
| A08 | `client.rs:326-338`；`client.rs:266-324` | `ModelProviderInput::new` 默认 kind=`openai_compatible`、enabled=true、default_model=None、api_key_env=None；客户端不校验 name 100/models 32/env 64/base URL 2048 | 共享 contract 常量/校验；默认值由服务端/契约；服务端权威 | P2 | store `models.rs:23-33` 与 UI `pages/models.rs:298-336` 已各自校验；客户端缺本地 UX 校验，错误要等服务端 400；不要做 env |
| A09 | `agents.rs:297-305`；`media.rs:93-101`；`memory.rs:140-147`；`skills.rs:231-236`；`knowledge.rs:372`；`market.rs:135-140`；`admin.rs:111-119,196-203` | Query 默认 limit 20（agents/media/memory/skills/knowledge/market）、50（admin users/audit）；offset 0；不 clamp 调用方传入值 | 共享 contract 默认值或服务端 `/v1/meta` 下发；客户端对 limit 做 min(服务端, 本地硬上限) | P2 | 分页默认是 UX，最大值是协议；目前每个模块一份，且客户端只把调用方值原样发出（gateway 400 兜底）；不要做 env |
| A10 | `plugins.rs:62-68` | `RuntimeToolInfo.enabled` 缺失默认 true | 共享 contract 默认；保留“缺省启用”语义 | P2 | 与 gateway 持久化偏好默认一致；这是协议兼容默认，不是配置；不要因为客户端默认值改变服务端行为 |
| A11 | 全 crate；`protocol.rs:835-841`；`protocol.rs:1108-1184` | 无通用请求体上限；`serialize_request_body` 直接 `serde_json::to_vec`；只有 per-API 本地校验（run_agent/media/knowledge/skills/agents 等） | 传输层增加硬上限；运营上限由部署配置/服务端能力下发；per-API 校验保留 | P2 | gateway 默认 64KiB（`chiron-gateway/src/config.rs:28-35`），媒体路由单独约 707KiB（`media.rs:66-72`）；客户端不知道路由差异，不应硬编码一个全局值；至少防 DoS 的绝对上限要有 |
| A12 | 全 crate（无代码） | 有限请求无自动重试、无并发上限、无 `Retry-After`/429 处理；只有 SSE clean EOF 重连 | 保留“副作用请求不自动重试”；可对幂等 GET 做有界重试；并发/队列由调用方或统一配置；不要做 env | P2 | `AuthState` 只用锁保护 token（`protocol.rs:154-158`）；没有请求队列；重试策略必须区分幂等；与 S01 一起设计 |
| K01 | `Cargo.toml:17-43` | `reqwest` default-features=false + rustls-tls-native-roots；tokio time；wasm `web-sys` 显式 features；无 `[features]`、无 `build.rs`、无 dotenv | 保留；依赖与平台策略走 Cargo，不引入构建期环境变量 | P2 | 仅 `http.rs:85` 的 `env!("CARGO_PKG_VERSION")` 是编译期；UA 版本随 Cargo；不要为 base URL/API 版本建 build.rs 注入 |
| K02 | `tests/*.rs` | 夹具：`127.0.0.1:0` 临时端口、`chiron_*` 假 token、`CHIRON_TEST_PROVIDER_KEY` 假 env 名、`UPSTREAM_KEY` 假 key；`std::env::temp_dir` 测试目录 | 测试夹具，不计生产配置 | P2 | 测试未读取真实 env；`CHIRON_TEST_PROVIDER_KEY` 只是 Provider 记录的 `apiKeyEnv` 字符串；不要把夹具名当生产 env 名 |
| K03 | `tests/preferences_rename.rs:104-111`；`tests/agents.rs:340-344` | 断言 client/gateway/store 的主题、语言、48KiB 一致 | 迁移到 contract 后改为断言 contract 常量；保留回归测试 | P2 | 这些测试证明重复值已存在；如果继续保留多份常量，必须保留此类守卫；建议单源后删重复断言 |

## 4. 重复冲突

### 4.1 跨 crate 的限额/默认值

| 值/行为 | chiron-client | gateway | store | UI | 判断/建议 |
|---|---|---|---|---|---|
| 消息 48 KiB | `AGENT_RUN_MESSAGE_MAX_BYTES`（`agents.rs:47`）；仅 `run_agent` 本地校验（`protocol.rs:1108-1124`）；`send_message` 不校验（`protocol.rs:928-937`） | `MESSAGE_CONTENT_MAX_BYTES`（`config.rs:35`）；`DEFAULT_MAX_BODY_BYTES=64KiB`（`config.rs:29`） | 未在 store 找到对应的消息 48KiB 常量（gateway 校验） | `pages/agents.rs:451-456` 使用 client 常量；普通 Chat 消息未在校验层看到 48KiB 常量 | **共享 contract 常量**，gateway 权威；client/UI 做 UX 校验；不要做 env。当前 `send_message` 缺失是 P03 |
| 密码 8–128 字节 | 无本地策略（`protocol.rs:876-895`）；仅序列化 | `PASSWORD_MIN_BYTES=8`/`MAX=128`（`auth.rs:113-115`） | 存储/哈希由 store 负责 | `pages/profile.rs:85-87` 另有一份 8/128 | **共享 contract 校验**；client 已正确委托服务端，不要为“一致性”再把策略复制进 client；P06 |
| 会话标题 200 字符 | 无本地限制（`protocol.rs:902-911`） | `SESSION_TITLE_MAX_CHARS=200`（`config.rs:442`） | 会话表存储 | `chat.rs:575-576` 另有一份 200 | **共享 contract 常量**；client 可选 UX 校验；不要做 env；P07 |
| 媒体 512 KiB | `MEDIA_MAX_BYTES=512KiB`、`MEDIA_ALLOWED_TYPES`、base64 上限、文件名 255（`media.rs:20-37`）并在 `protocol.rs:1126-1184` 本地校验 | 复用 store 的 `MEDIA_MAX_BYTES`；上传路由 body 上限约 707KiB（`media.rs:66-72`） | `MEDIA_MAX_BYTES=512KiB`、`MEDIA_ALLOWED_TYPES`、`MEDIA_DEFAULT_PAGE_LIMIT=20`、`MEDIA_PAGE_MAX_LIMIT=100`（`media.rs:39-53`） | 通过 client 常量/API 展示 | 业务限额与分页限额应**共享 contract**；若部署可调，由服务端能力下发，client 取 min；P04 |
| 请求体 64 KiB | 无通用上限；只 per-API 校验；media 例外约 707KiB | `DEFAULT_MAX_BODY_BYTES=64KiB`，可由 `CHIRON_GATEWAY_MAX_BODY_BYTES` 覆盖（`config.rs:29,123,571-583`）；media 路由单独上限（`media.rs:66-72`） | 未定义通用请求体上限 | 无 | 不应把 64KiB 硬编码进 client；由服务端能力/路由契约下发，client 只保留防 DoS 的绝对上限；A11 |
| Provider name 100 / models 32 / env 名 64 / base URL 2048 / model 200 | 无本地校验；只有 kind/enabled/default_model 默认值（`client.rs:326-338`） | 使用 store 校验；注册表拒绝非法输入 | `PROVIDER_NAME_MAX_CHARS=100`、`PROVIDER_API_KEY_ENV_MAX_CHARS=64`、`PROVIDER_MODELS_MAX_COUNT=32`、`PROVIDER_BASE_URL_MAX_CHARS=2048`、`PROVIDER_MODEL_MAX_CHARS=200`（`models.rs:23-33`） | `pages/models.rs:298-336` 各自校验 name/env/models/base URL（如 name 100、env 64、models 32） | **共享 contract 常量/校验**；client 补本地 UX 校验；env 名只是引用，不是密钥，不要读取 env；A08 |
| Provider kind | `MODEL_PROVIDER_KIND_OPENAI_COMPATIBLE="openai_compatible"`（`client.rs:259`） | 使用 store 类型 | `PROVIDER_KIND_OPENAI_COMPATIBLE`（`models.rs:21`） | 使用字符串 | **共享 contract 常量**；P10 |
| 主题/语言默认 | `AVAILABLE_THEMES`/`AVAILABLE_LANGUAGES`、`DEFAULT_THEME=chiron-dark`、`DEFAULT_LANGUAGE=zh-CN`（`client.rs:42-59`） | `preferences.rs:32-44` 同值 | `model.rs:44-50` 同值 | 启动 seed 也是 `ChironDark` + `ZhCn`（`chiron-web/src/lib.rs:30-35`、`chiron-desktop` 入口） | 事实有 3-4 份，`tests/preferences_rename.rs:104-111` 用断言硬保持一致；**共享 contract 常量 + 服务端偏好默认**；用户偏好走 `/v1/preferences`，不做 env；P02 |
| 通知 kind | `turn_failed`/`turn_interrupted`（`client.rs:532-542`） | `notifications.rs` 文档/查询 | `model.rs:198-207` 枚举字符串；schema v6 | 使用 client 常量渲染 | **共享 contract 枚举**；客户端允许未知 kind 透传，这是前向兼容；P14 |
| SSE heartbeat / idle | 无 heartbeat 常量和 idle timeout；只有 500ms 重连 | `DEFAULT_SSE_HEARTBEAT_INTERVAL_SECS=15`（`config.rs:53`），可用 `CHIRON_GATEWAY_SSE_HEARTBEAT_SECS` 覆盖 | 不涉及 | 不涉及 | 服务端心跳可配置而 client 不知道；应通过未来 `/v1/meta` 下发 heartbeat 或由部署配置显式给 idle timeout；S02 |
| Turn timeout / request timeout | 30s 通用请求；无 turn 专用超时（`config.rs:10`） | `DEFAULT_REQUEST_TIMEOUT=15s`（`config.rs:38`，provider 请求）；`DEFAULT_TURN_TIMEOUT=300s`（`config.rs:47-50`） | 不涉及 | UI 没有超时常量 | **不是一个语义**：client 的 30s 是 HTTP 请求超时，gateway 的 15s 是 provider 请求超时，turn 另有 300s；client 不能把三者混为一个值；P0/T01 |
| 分页默认 20/50、最大 100 | 各 Query `Default`；12 个左右常量；不 clamp | 多复用 store；admin 有自己的包装常量（`admin.rs:58-73`） | agents/knowledge/media/memory/skills 默认 20、最大 100；admin users/audit 50/100 | 页面有各自的 100/7 天等常量（页面审计范围） | 默认值属 UX，可由服务端能力下发；最大值是协议不变量，应共享 contract；client 应 clamp；A09 |
| 默认模型/Provider 名 | **无**默认模型名/Provider 名；只从 `GET /v1/models`、`/v1/models/providers` 读 | registry/legacy env 解析；legacy 可能来自 `CHIRON_OPENAI_*`（gateway/desktop 范围） | provider 记录有 `default_model`，但非客户端默认 | 页面读取服务端数据 | 客户端现状正确：不硬编码模型/Provider 名；不要把 legacy env 名搬进 client；A08 只补输入校验 |

### 4.2 native 与 wasm 的漂移

| 方面 | native（`http.rs`/`native_sse.rs`） | wasm（`wasm.rs`） | 风险/建议 |
|---|---|---|---|
| base URL | 由调用方/桌面 `ServiceInfo` 传入 | 由 `chiron-web` 的同源 origin 传入（不在 client 内） | 共用 `ClientConfig::new` 校验；Web 的独立 API 源问题属 ui-core B1；client 不新增 env |
| headers | `reqwest` header；含 `User-Agent` | `web_sys::Headers`；无自定义 UA/版本头 | 值一致但字面量重复（T07）；建议共享常量，并增加两端一致的版本 metadata header（T06） |
| 超时 | connect 10s + request 30s；reqwest 总超时 | 无 connect 阶段（接受但忽略 config.connect_timeout）；`AbortController` 总超时；定时器为 `i32` 毫秒，超长值截断 | 统一配置层对超时设上下界；文档已说明 connect 差异（T02/T05） |
| 重定向/代理 | 不跟随重定向，3xx 映射为 `HttpStatus`；`no_proxy()` | 不跟随重定向，`Opaqueredirect`/`redirected` 映射 `InvalidResponse`；`mode=cors`；CORS 拒绝与网络失败同为 `Connect` | 安全策略一致；失败分类不同是平台限制，UI 文案需接受；不要用 env 改代理/重定向（T08） |
| 响应体 | `content_length` + `chunk()` 累计；8 MiB | `content-length` + `ReadableStream` 累计；8 MiB | 语义一致；上限拆分时两端同改（T03） |
| SSE 读取 | `response.chunk()`；无 idle timeout；握手 `tokio::time::timeout` | `reader.read()`；无 idle timeout；握手 `AbortController` 后 disarm | 语义一致，但两份状态机重复（S02/S05）；建议共享状态机 + 共享 idle/retry 策略 |
| 连接关闭/杀流 | drop stream 停止读取；服务端 EOF 触发重连 | drop `PendingFetch` abort；drop stream 关闭 fetch | 行为意图一致；共享状态机时保留平台差异的 drop 语义 |
| 错误映射 | `map_transport_error`（timeout/connect/body/request）；`map_http_error` 统一 401/错误体 | `fetch_rejection`（超时或 connect）、`body_read_error`（timeout/body）、`check_response`（InvalidResponse）、`map_http_error` | 同属 `ClientError`，但 wasm 额外有 CORS/opaque/redirect 分支；建议补一组跨平台错误分类测试；不要统一成“全部 Connect” |
| token 存储 | 仅内存；克隆共享 `AuthState` | 仅内存；克隆共享 `AuthState` | 一致；持久化应通过 `TokenStore` 注入，平台实现不同但接口一致（P01） |
| API 方法分发 | `http.rs` 实现约 50 个 trait 方法，逐个调用 protocol helper | `wasm.rs` 再实现一遍，逐个调用同一 helper | 每加一个 API 要改两处；建议单 `ChironClient` 实现 + `Transport` trait，native/wasm 只提供 send/stream；P2 但影响长期漂移 |
| TLS | `rustls-tls-native-roots`，使用系统根 | 浏览器信任库 | 远程自签名/企业根需要显式部署配置；不要在客户端加“忽略证书”开关；P11 |

### 4.3 结论

- `protocol.rs` 已把 wire 解析、endpoint、请求体、错误脱敏、token 状态集中起来，native/wasm 在协议语义上基本一致；这是现有架构的优点，不应为了“统一配置”把协议常量搬到数据库/env。
- 真正的重复在两处：**（a）限额/默认值的多 crate 复制**，**（b）native/wasm 的 transport/SSE/方法分发复制**。前者用 `chiron-contract` 统一字段/协议限额，后者用 `Transport` trait + 共享 SSE 状态机收敛；两者都不需要新增环境变量。
- 测试中的一致性断言（`tests/preferences_rename.rs:104-111`、`tests/agents.rs:340-344`）已经证明跨 crate 常量会漂移；如果短期内不迁 contract，至少应把这类断言扩展到所有共享限额。

## 5. 保留常量

以下值应继续留在编译期；其中一部分应单源到 `chiron-contract`，但不应变成运行配置或 env。

| 类别 | 例子 | 保留理由 | 运行时配置？ |
|---|---|---|---|
| API 版本与路径 | `AUTH_SESSION_PATH`≈`/v1/auth/session`、`SESSIONS_PATH`、`EVENTS_PATH`（`protocol.rs:70-95`） | 客户端与网关的协议契约；版本升级需要同步发布，不能让部署随意改路径/版本 | **否** |
| HTTP header/MIME | `Accept: application/json`、`Content-Type: application/json`、`Authorization`、`Accept: text/event-stream`、`Cache-Control: no-cache`、`Last-Event-ID`（`protocol.rs:97-99`、`http.rs:132,143`、`native_sse.rs:61-62`） | 协议/安全语义；`Authorization` 更是安全边界 | **否** |
| 认证/安全 | `Bearer` 格式（`protocol.rs:143-145`）、token 可见 ASCII 校验（`133-135`）、401 只清本次 token（`248-255`）、token 不入 URL、错误脱敏前缀/敏感 key（`1412-1432`） | 失败关闭与防泄漏；不能用配置放宽 | **否** |
| 错误截断 | 240 字符、错误码 64 字符（`protocol.rs:100-101`） | 防日志/错误回显过大；属安全默认 | **否**（硬上限） |
| 枚举/状态 | 审批 `approve`/`reject`/`edit`（`1187`）、回合 `completed`/`failed`/`cancelled`（`2760`）、通知 kind（`client.rs:532-542`）、角色（`admin.rs:28-47`）、Provider kind/source（`client.rs:259`、`protocol.rs:1922-1950`） | 协议/权限/状态机不变量；应共享 contract | **否** |
| 时间与 wire 格式 | RFC3339 解析、Unix 毫秒、camelCase/snake_case 别名、`success/data` 包络、`items`/`sessions`/`messages` 分页形状（`protocol.rs:1539-1667,1731-1806,2782-2856`） | 协议兼容/序列化不变量 | **否** |
| 主题/语言值 | `chiron-light`/`chiron-dark`、`zh-CN`/`en-US`/`ar`（`client.rs:42-59`） | 产品设计/协议值；可共享 contract，但不应由用户输入任意字符串 | **否**；默认值可服务端偏好下发 |
| SSE 解析语义 | CRLF/LF、BOM、注释、`data` 多行拼接、`event` 缺省 `message`、`id` 不含 NUL（`sse.rs:67-158`） | SSE 规范/协议不变量 | **否** |
| SSE 重试边界 | 最小/最大延迟、退避系数、最大次数、抖动上限 | 安全/可用性边界；应固定上限，避免重试风暴 | 可配置**但受 L0 硬边界约束** |
| 绝对容量上限 | 单响应/错误体/SSE 事件/请求体的硬上限（建议值见 §6） | 防内存/DoS；即使服务端错误也不能突破 | 运营值可配置，**硬上限不可** |
| Base64 表 | `BASE64_ENCODE_TABLE`（`media.rs:204-205`） | 标准编码实现，不是配置 | **否** |
| 字段/协议限额 | 48KiB 消息、512KiB 媒体、32KiB 文档、16KiB instructions、64/100/200/280/4000 等字符上限、Provider name/models/env、密码 8–128、标题 200 | 产品/协议/数据库约束；应共享 contract，服务端权威 | **否**（不要做 env/DB 可调键，除非产品明确改变限额并升级 contract） |
| 分页最大值 | page max 100、workspace depth 3/limit 500 等 | 服务端查询上限/协议不变量 | **否**（默认值可下发） |
| 默认模型/Provider 名 | 客户端无默认；Provider 列表来自服务端 | 正确：不硬编码模型/Provider | **否** |

## 6. 配置层建议（不实现）

### 6.1 分层模型

| 层 | 内容 | 载体 | 客户端关系 |
|---|---|---|---|
| L0 编译期不变量 | API 路径/版本、header/MIME、wire/枚举、token 校验与脱敏、时间格式、TLS/重定向/代理/credentials/cache 策略、绝对容量上限、SSE 解析语义/重试边界 | `chiron-client` 常量 + `chiron-contract` | 直接使用；不从 env/DB/远端改 |
| L1 部署/连接配置 | `connection.api_url`、`allow_insecure`、TLS 模式/固定串、代理、各类超时/上限、SSE 策略、默认 metadata headers | 桌面/Web 宿主的统一配置文件或管理接口（不是 wasm env） | 宿主解析后构造 `ClientConfig`/传 transport；client 不读文件/env |
| L2 服务端策略/能力 | turn timeout、SSE heartbeat、请求体/路由限额、分页默认、Provider/媒体等部署限额、feature/capability、未来 `/v1/meta`/`/v1/client/config` | 带版本的 HTTP 契约；失败关闭；只收紧不放宽安全边界 | 未来用单独 typed client 消费；当前不存在，不在本次实现 |
| L3 用户偏好 | theme、language（现有 `/v1/preferences`）；未来字号、密度、时区等 | 现有 preferences API | 经 `ChironClient` 读写；不是 `ClientConfig` |
| L4 本地授权 | CUA 设备同意、根目录/写授权、token 的 DPAPI 持久化 | 本地 UI/DPAPI/ACL；不是 config | client 不读；桌面壳/设备桥负责；见 `reports/production-remote-cua-design.md` |
| 环境变量 | 仅启动定位（如 `CHIRON_CONFIG_PATH`/`CHIRON_DATA_DIR`）与密钥引用（Provider 的 `api_key_env`） | 启动层/密钥引用 | **chiron-client 不新增任何 env 读取**；不把 L1/L2/L3/L4 搬进 env |

### 6.2 `ClientConfig` 如何接入

建议把“连接端点”和“传输策略”分开，而不是继续扩大一个不可变 struct：

```text
ClientEndpoint（构造后不可变）
  base_url: Url
  allow_insecure_http: bool       // 默认 false；只对当前 URL 生效
  tls: TlsPolicy                  // 证书校验不可关闭；可选固定/信任根模式
  proxy: ProxyPolicy              // 默认 no_proxy；如支持企业代理，走显式配置

ClientTransportPolicy（可重建/可热，受上下界）
  request_timeout, connect_timeout, turn_timeout/long_request_timeout
  sse_handshake_timeout, sse_idle_timeout, sse_reconnect
  sse_backoff_min/max, sse_jitter, sse_max_retries
  max_response_bytes, max_error_bytes, max_sse_event_bytes, max_request_bytes
  default_metadata_headers      // 仅允许非安全 metadata；禁止覆盖 Authorization/Host/Content-Length/Cookie
```

- **构造时不可变**：`ClientEndpoint`（base URL、TLS、allow_insecure、代理策略）。切换这些必须销毁/重建 `HttpChironClient`，同时清掉旧 `TokenStore` 条目；旧 token 不得跨 base URL 复用。
- **可热/可重建**：超时、容量上限、SSE 策略。最简单是先通过重建 transport 生效；如果产品要求运行中调整，可用 `ArcSwap`/`RwLock<ClientTransportPolicy>`，但每次读取都要应用上下界。`ClientConfig` 现在没有这些入口（T05）。
- **可每次请求**：trace/request ID、幂等 GET 的重试偏好、可选的单次 timeout 覆盖（受 L0/L1 上限约束）。这些应是 `RequestOptions`，不要改全局默认；`run_turn`/`run_agent` 应自动使用 `turn_timeout`，而不是调用方手工传 30s。
- **保持不放进 client config**：token（走 `TokenStore`/AuthState）、CUA 授权（L4）、更新源（L0/宿主）、feature flag（L2）。不要让 `ClientConfig` 变成“什么都能塞”的 JSON。
- **验证边界示例**（具体数值需产品确认，不在本次实现）：request/turn 超时 >0 且不超过某个上限（例如 10 分钟；turn 可放宽到服务端 turn 上限+余量）；connect ≤2 分钟；SSE idle ≥ 2× heartbeat 且 ≤10 分钟；重连退避 100ms..60s、重试次数 0..10；max response 1KiB..64MiB、error 16KiB..1MiB、SSE event 16KiB..4MiB；所有上限至少小于 wasm 定时器/32 位可用范围，避免 `timer_millis` 静默截断。

### 6.3 超时策略（修 P0 的最小方向）

1. 区分三类请求：
   - **普通有限请求**（列表、读取、登录、偏好、模型探活）：`request_timeout`（默认 30s 可保留）。
   - **长回合请求**（`run_turn`、`run_agent`，以及未来可能阻塞到终态的设备/CUA 调用）：`turn_timeout`/`long_request_timeout`，默认至少覆盖服务端 `turn_timeout`（gateway 默认 300s）+ 网络/落库余量（例如 +30s）；或把 `run_turn` 改为“提交 + SSE 拿到终态事件”，避免单个 HTTP 请求阻塞数分钟。
   - **SSE 握手**：`sse_handshake_timeout`，默认与普通请求一致；**SSE 流**：`sse_idle_timeout`，默认 ≥3× 服务端心跳（gateway 默认 15s，即 ≥45s），并显式退出/重连，而不是无限等。
2. Web 入口当前没有覆盖点（`chiron-web/src/lib.rs:147-158`）；在统一配置层落地前，至少应让 Web 用 `DEFAULT_TURN_TIMEOUT`（≥300s）构造 `run_turn` 所需 client，或改为 SSE 终态；不要只依赖 `ClientConfig::new(origin)` 的 30s。
3. 桌面已有 `request_timeout_secs`（1..600）可作为 L1 输入，但它目前同时作用于普通请求与 `run_turn`；建议拆成普通/回合两档，并在 `ClientConfig` 上体现。不要把超时改成 env。
4. 网关的 turn timeout/heartbeat/body 限额可由服务端 `/v1/meta` 或 `client_config` 下发；client 取其值并施加本地上下界。在契约不存在前，默认值以“宁可让回合等更久、不要 30s 就中止”为原则。

### 6.4 TokenStore 与存储键

- 现状：两端都只在 `AuthState` 内存中；没有 localStorage/sessionStorage，没有 key/prefix；这是**安全默认**，不要为了“记住登录”直接加浏览器存储。
- 建议接口（不实现）：

```text
trait TokenStore {
    fn load(&self, base_url_key: &str) -> Option<Token>;
    fn store(&self, base_url_key: &str, token: &Token) -> Result<(), Error>;
    fn clear(&self, base_url_key: &str);
}
```

- key：完整规范化 `base_url`（scheme+host+port+path）的哈希，而不是裸 host；不同路径/实例不能共用 token。桌面实现走用户范围 DPAPI；wasm 默认内存实现；如果 Web 必须跨刷新，优先由网关提供同源 httpOnly cookie（客户端不再读 token），否则不要持久化。不要使用 localStorage/sessionStorage，也不要把 token 写到 `config.json`/env/日志。
- 生命周期：401 只清本次使用的 token（保持现有语义，`protocol.rs:248-255`）；logout 先清本地（保持）；切换 base URL/allow_insecure/TLS 时清对应 token；持久化恢复后先用 `GET /v1/auth/session` 验证，再进入 UI。上述与 `reports/production-remote-cua-design.md` §116 的方向一致。
- 当前 `AuthState` 的克隆共享和 `clear_if` 并发语义很好，迁移到 `TokenStore` 时应保留；不要把 token 持久化逻辑写进 transport 层。

### 6.5 Headers / User-Agent

- 默认 metadata headers 走受控 allowlist：例如 `X-Chiron-Client-Version`、`X-Request-Id`/trace header；由 client 自动生成或由调用方传入，但绝不能允许覆盖 `Authorization`、`Host`、`Content-Length`、`Cookie`、`Origin`。值应为可见 ASCII，长度受限。
- native 保留 `User-Agent: chiron-client/<version>`；wasm 无法改浏览器 UA，建议统一发 `X-Chiron-Client-Version`（需要网关 CORS 允许该 header，与现有 `Authorization`/`Cache-Control`/`Last-Event-ID` 一起声明）。这能补齐两端可观测性，不需要 env。
- 不要自动加 `X-Forwarded-For`、租户 header 或鉴权旁路；tenant/user 来自 token，代理头由部署层处理。
- 自定义 header 的 UI/配置入口不应存在；如果企业部署必须加，只通过 L1 的受控 allowlist 配置，并做 CORS/重定向/日志脱敏检查。

### 6.6 远程连接/API URL/允许不安全/TLS

| 配置 | client 侧消费 | 生效方式 | 失败语义 |
|---|---|---|---|
| `connection.api_url`（L1） | 宿主解析后传给 `ClientConfig::new`；保留 http/https、无 userinfo/query/fragment、路径前缀；不得从 wasm env 读 | 重启/重建 client | 非法 URL 拒绝启动；不要静默回退到同源/默认地址 |
| `connection.allow_insecure`（L1） | 传给 `ClientEndpoint`；默认 false；仅当前 URL 生效，URL 变更加重新确认；只允许回环或显式 `true` 的非回环 `http` | 重启/重建 client | 未确认的非回环 http 拒绝；绝不把 `allow_insecure` 当成“关闭 TLS 校验” |
| `connection.tls`（L1） | native 传入 reqwest TLS 配置；wasm 由浏览器信任库处理；可固定证书/SPKI 则原生实现 | 重启/重建 client | 校验失败拒绝；不提供“忽略证书”开关；不允许 env 覆盖 |
| `connection.proxy`（L1，可选） | 默认保持 `no_proxy()`；如企业需要，显式配置代理 URL/allowlist | 重启/重建 client | 代理不可用失败关闭；不要在客户端自动继承系统/env 代理 |
| `cua.*`（L2/L4） | **不进入 `ClientConfig`**；设备本地 `ConsentGate` + 服务端策略取交集；client crate 不读 | 每次调用/策略刷新 | 默认关闭；未授权/离线/隔离策略/策略失效 fail-closed；客户端不能单方面开启 |
| `update.*`（L1/L0） | **不进入 `ClientConfig`**；更新仓库/公钥/签名策略是编译期 L0，更新通道/检查可作为本地 L1；client 不负责下载/验签 | 更新器/宿主 | 验签失败保留当前版本；不以 env 覆盖更新源；不静默降级安全设置 |
| 服务端 `meta/capabilities`（L2，未来） | 单独 typed DTO；只用于 turn timeout/heartbeat/路由限额/能力；不用于放宽 TLS/CUA 授权；版本不兼容则拒绝/降级为安全默认 | 登录/刷新时拉取 | 安全类能力失败关闭；普通展示能力可保留上次确认值并标注过期 |

**CUA 特别说明**：CUA 的“总开关/逐次/会话/永久授权”是设备本地用户同意，不是 `ClientConfig` 的布尔值，也不应由服务端单方面开启；客户端/网关只能在服务端策略与本地授权都允许时执行。当前 client 没有 CUA 配置字段，这是正确的，不要为了“统一配置”新增 `cua_enabled` env 或 UI 假开关。参见 `reports/production-remote-cua-design.md` §4/§5。

**更新源特别说明**：更新仓库、签名公钥、资产名校验必须编译期固定；更新通道可以本地配置，但不应成为任意 URL 输入，也不应读取环境变量。当前 client crate 不包含更新逻辑；未来也不应把更新配置放进 `ClientConfig`。

### 6.7 接入顺序与守卫

1. 先修 P0 超时语义（普通/回合/SSE 三档），哪怕暂时不引入完整配置层；这是最低风险、最高收益。
2. 引入 L1 的 typed transport 配置（`ClientEndpoint` + `ClientTransportPolicy`），宿主负责解析文件/DB/服务端能力；client 只接收解析后的值。不要新增 `CHIRON_CLIENT_*`。
3. 把 `TokenStore` 作为注入接口，先桌面 DPAPI/内存，再考虑 Web 同源 httpOnly cookie；不要 localStorage。
4. 把共享限额/枚举迁到 `chiron-contract`；迁移前保留现有 parity 测试并扩展到所有重复常量。
5. 再处理 SSE 重连/心跳/上限拆分、native/wasm 状态机合并、API 方法单实现 + Transport trait；这些是可靠性/可维护性收益，不应阻塞 P0。
6. CI/评审守卫建议：
   - `chiron-client/src` 禁止新增 `std::env`/`option_env!`/build.rs 配置注入；唯一允许 `env!("CARGO_PKG_VERSION")`。
   - `chiron-client/src` 禁止 localStorage/sessionStorage（静态检查 + 评审）。
   - 共享 contract 常量修改必须跑 gateway/client/UI 的 parity/契约测试；新增限额必须同时加“客户端不重复/服务端权威”的测试。
   - 增加长回合超时、SSE idle/重连/retry、错误体上限、TokenStore、allow_insecure 的测试；不要只测 200 正常路径。

## 7. Top 10

| # | 优先级 | 事项 | 动作 |
|---:|---|---|---|
| 1 | **P0** | T01：30s 请求超时压过 300s 回合预算 | 拆出 `turn_timeout`/长请求超时（或改用 SSE 终态）；Web 默认不要 30s 卡死；服务端下发 turn timeout 时取“服务端+余量”，并设上限 |
| 2 | P1 | T05：`ClientConfig` 不可变、无 headers/per-request | 引入解析后的 `ClientEndpoint` + `ClientTransportPolicy`；保留校验与硬上限；headers 仅受控 metadata；补热更新/重建策略 |
| 3 | P1 | S02/S03：SSE 无 idle/heartbeat 超时、忽略 `retry:` | 解析服务端 `retry:`；加 `sse_idle_timeout`（≥3× heartbeat）与显式失败/重连；服务端心跳/超时通过未来能力契约下发 |
| 4 | P1 | S01/T04：仅 clean EOF 重连、固定 500ms、无退避/抖动/最大次数 | 瞬时读错误/重连失败有界重试；指数退避+抖动+最大次数；区分幂等订阅与副作用请求，最终显式报错 |
| 5 | P1 | T03：8 MiB 同时用于成功/错误/SSE | 拆分 `max_response_bytes`/`max_error_bytes`/`max_sse_event_bytes`；错误体小上限；保留硬上限；两端同步改 |
| 6 | P1 | P01：token 仅内存、无 `TokenStore` | 注入 `TokenStore`；桌面 DPAPI、wasm 内存；Web 如需持久化优先同源 httpOnly cookie；key 用完整 base URL 哈希；401/logout/URL 切换清理 |
| 7 | P1 | P11：接受任意非回环 `http://`、无允许不安全策略 | `ClientConfig` 增加 allow_insecure/回环判定或由宿主强制；默认拒绝非回环明文；TLS 校验不可关；URL 变更清 token |
| 8 | P1 | P02/P03/P04：主题语言/48KiB/媒体 512KiB 多份且不一致 | 迁 `chiron-contract` 单源；client/UI 做 UX 校验，gateway 权威；`send_message` 补 48KiB 校验；媒体限额可由服务端能力下发 |
| 9 | P2 | P08/S05：API 路径/header/SSE 状态机与 API 方法在 native/wasm 两套 | 提取 API prefix/path/header 常量；共享 SSE 状态机；单 `ChironClient` 实现 + `Transport` trait，native/wasm 只实现 send/stream |
| 10 | P2 | A09/A11/A12：分页默认、请求体上限、重试/并发策略缺失 | 分页默认/限额共享或服务端下发并 clamp；传输层加请求体硬上限（per-route 例外由服务端契约）；幂等 GET 可选有界重试，副作用不自动重试；不加 env |

## 8. 计数、未发现与未决

- 硬编码项表 **43 项：P0 1 / P1 11 / P2 31**。
- 生产运行时环境变量 **0**；编译期 Cargo env **1**；`build.rs` **0**；`[features]` **0**；token/localStorage/sessionStorage key **0**；`ClientConfig` 字段 **5**，可热更新字段 **0**；自定义 header 入口 **0**；SSE idle timeout **0**；有限请求自动重试 **0**；并发上限 **0**；默认模型/Provider 名 **0**；默认 base URL **0**；更新/CUA 配置字段 **0**。
- 未发现：`std::env`/`option_env!`/`dotenv` 在客户端生产源码中的读取；`build.rs`；业务 `[features]`；localStorage/sessionStorage/IndexedDB 键；token 存储键/前缀（当前没有持久化）；默认模型名/Provider 名；文档/GitHub/更新/CUA 链接或 URL；轮询/退避定时器（SSE 重连除外）；feature flag；`/v1/meta`、`/v1/capabilities`、`/v1/client/config` 等配置端点。
- 未决/需产品确认：
  - 远程模式是否允许非回环 `http`（建议仅开发/显式确认，生产默认拒绝）；`allow_insecure` 的 UI 与本地确认流程。
  - 长回合是继续阻塞 `run_turn` 还是改为“提交 + SSE 终态”；若保留阻塞，Web 的默认 turn timeout 必须 ≥ 服务端 300s + 余量。
  - 媒体/消息/Provider 等限额是否需要部署级调整；如需，服务端能力契约的字段与版本策略。
  - Web 是否要跨刷新持久化 token；优先 httpOnly cookie 还是继续内存。
- 本次未修改任何代码/配置/CI，未提交；`chiron-contract` 的统一常量、服务端 `/v1/meta` 与 `TokenStore` 都是后续工作，不在本报告中实现。
