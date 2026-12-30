# chiron-engine / chiron-store / chiron-contract 硬编码配置与环境变量审计

- 仓库：`D:\desket\compare\chiron`，分支 `gpui-kit`，HEAD `1068f37`。
- 审计时工作树已有未提交修改（例如 `chiron-store/src/{lib,migrations,models}.rs`、若干 gateway/UI 文件）；本报告按**当前工作树**行号记录，已在相关条目标注。
- 方式：纯只读代码搜索/阅读；未运行 cargo、未启动浏览器/CUA、未修改源码/文档/CI、未提交。唯一新增文件为本报告。
- 范围主体：`rust/crates/chiron-engine/src/**`、`rust/crates/chiron-store/src/**`、`rust/crates/chiron-contract/src/**`，并扫过三者 `tests/**`（测试夹具不作为生产问题）。旧 Go/Python 栈不在范围。
- 为核对重复/冲突，少量只读查看了 `chiron-desktop`、`chiron-cli`、`chiron-gateway`、`chiron-ui`；这些内容标注为「参照，非本报告主体」，不改变本报告只读结论的归属。
- 统计口径见文末；不含任何凭据值。

## 1. 结论摘要

1. 三个 crate 的**生产源码只有 1 个进程环境变量读取点**：`CHIRON_WORKSPACE_ROOT`（engine `workspace.rs`）。engine 的 provider 配置全部由构造器注入，**不读取** `CHIRON_OPENAI_*`；实际读取 provider 环境变量的是装配层 `chiron-desktop` / `chiron-cli`（范围外，见 2.2）。
2. `chiron-store` 与 `chiron-contract` **没有任何环境变量读取**。store 的 `model_providers.api_key_env` 只保存**环境变量名**，凭据由 gateway 在构造 Provider 时读取进程环境。
3. 最大的一类可运营硬编码是 engine 的 OpenAI 超时/连接池/重试参数、`max_steps=40`、工作区大小/列举限制，以及 store 大量内容/分页上限。它们散落在各 crate 常量中，未形成统一配置契约。
4. store 已有三类持久化配置：全局任意 JSON 的 `settings`、每用户 `user_preferences`、部署级 `model_providers`。但 `settings` **没有 key 白名单、无值大小上限、无 schema 校验、无审计、无并发版本**；`model_providers` 只有 base URL/模型/凭据引用，承载不了超时、并发等运行参数。缺少统一的「已校验运行时配置」读写/解析/热更新 API。
5. 应保留为编译期/安全不变量的有：schema 版本与迁移 SQL、DB 外键/约束、协议端点与 SSE 事件/家族版本、消息角色与审批枚举、Argon2id/令牌格式（位于 gateway）、密钥环境变量名格式、脱敏与错误/事件大小上限、工作区路径逃逸守卫、媒体类型白名单。应运行时可调的则是超时、重试、并发、默认模型、最大步数/输出、工作区/内容上限（在硬顶之下）、分页上限、PRAGMA 超时等。
5. 先决条件：在把任何运维项写进 `settings` 之前，必须补齐类型化配置 API（schema、大小上限、审计、revision/CAS、key 命名空间、缓存/热更新语义）。否则只是把硬编码换成无校验的 JSON。

## 2. 配置/环境变量清单

### 2.1 范围内的生产读取

| 名称 | 位置 | 默认 | 读取时机 | 可否迁至运行时配置 | 建议 |
|---|---|---|---|---|---|
| `CHIRON_WORKSPACE_ROOT` | `rust/crates/chiron-engine/src/workspace.rs:34`（常量）、`:529`（读取 `env::var_os`） | 未设置或空/空白时，为 `<data_dir>/workspace`（`:493-515`，`WORKSPACE_DIR_NAME`） | 每次显式调用 `workspace_root_override_from_env()` 时读取；无缓存，由调用方决定进程生命周期内读几次 | **可以**。它决定数据根下的工作区位置，纯部署/运维配置 | P0：迁为 `workspace.root` 部署配置；环境变量仅作过渡回退并记录「已弃用」。仍须保留：绝对路径、非文件系统根、目录存在性、逃逸守卫等校验 |
| `CARGO_PKG_VERSION`（`env!`） | `rust/crates/chiron-engine/src/config.rs:316`（`OPENAI_USER_AGENT`） | crate 编译版本 | **编译期**展开，运行时不可变 | 否 | 保留。User-Agent 是构建元数据，不是运营配置；无需 runtime 化 |

补充：
- engine 的 provider 构造函数只接收 `OpenAiCompatibleConfig { base_url, model, api_key, timeouts, include_usage }`；`base_url`/`model` 由调用方传入（`chiron-engine/src/openai.rs:115-131`）。engine 内**没有** API key、base URL 或默认模型的环境变量读取。
- 测试中的 `std::env::temp_dir()`（store 多个测试）只是临时目录夹具，不算生产配置。
- `chiron-store`：0 处；`chiron-contract`：0 处。

### 2.2 范围外但直接影响到目标的事实（装配层，非本报告主体）

- `rust/crates/chiron-desktop/src/agent.rs:21-31` 读取：`CHIRON_OPENAI_API_KEY`、`CHIRON_OPENAI_MODEL`、`CHIRON_OPENAI_BASE_URL`、`CHIRON_OPENAI_CONNECT_TIMEOUT_SECS`、`CHIRON_OPENAI_RESPONSE_TIMEOUT_SECS`、`CHIRON_OPENAI_IDLE_TIMEOUT_SECS`。
- `rust/crates/chiron-cli/src/provider.rs:12-16` 只读取前三个（`API_KEY` / `MODEL` / `BASE_URL`），超时沿用 engine 默认值。
- desktop 默认 base URL 为 `https://api.openai.com/v1`（`agent.rs:33`）；CLI 也各自定义同一默认值（`provider.rs:18`）。**model 没有默认值，必须由环境变量给出**。
- `CHIRON_GATEWAY_*`、`CHIRON_GATEWAY_MARKET_STORE_*` 等 gateway 环境变量不在本报告审计范围。
- 结论：用户目标「生产版最小化环境变量」在本报告范围内的第一步是工作区根；要真正去掉 provider 环境变量，必须由 desktop/CLI/gateway 装配层把 provider 默认值迁到 `model_providers`/配置读写 API，并定义密钥引用（见 §6.2、§6.3）。

## 3. 硬编码项表

说明：同一行可能合并若干同类常量；`保留` 表示不建议 runtime 化或仅可在编译期硬顶内下调配。文件路径相对于仓库根。

### 3.1 engine：provider / 运行 / 工作区 / SSE 客户端（22 行）

| ID | 文件:行 | 当前值 | 目标来源/键 或结论 | 优先级 | 备注 |
|---|---|---|---|---|---|
| E1 | `rust/crates/chiron-engine/src/config.rs:272`；`runtime.rs:155, 220, 300` | `DEFAULT_MAX_STEPS = 40`；`AgentRuntime::with_max_steps` 可覆盖，但 gateway 从不调用（`chiron-gateway/src/agent.rs:831`） | 部署配置 `agent.max_steps`，允许 per-agent 覆盖，硬顶保留编译期（如 200） | P0 | 当前 40 为**事实上的不可配置默认值**；agent profile 的 model/tools 也未接入运行链路 |
| E2 | `config.rs:319` | `OPENAI_CONNECT_TIMEOUT_MS = 10_000` | `provider.runtime.connect_timeout_ms` | P1 | desktop 另有 `CHIRON_OPENAI_CONNECT_TIMEOUT_SECS` 默认 10，重复定义（见 D1） |
| E3 | `config.rs:321` | `OPENAI_RESPONSE_TIMEOUT_MS = 60_000` | `provider.runtime.response_timeout_ms` | P1 | 与 desktop 默认 60 重复；仅约束响应头 |
| E4 | `config.rs:323` | `OPENAI_IDLE_TIMEOUT_MS = 120_000` | `provider.runtime.idle_timeout_ms` | P1 | 流式正文空闲超时；desktop 默认 120 重复 |
| E5 | `config.rs:325` | `OPENAI_POOL_IDLE_TIMEOUT_MS = 90_000` | `provider.runtime.pool_idle_timeout_ms` | P2 | 连接池参数，按部署调优 |
| E6 | `config.rs:327` | `OPENAI_POOL_MAX_IDLE_PER_HOST = 8` | `provider.runtime.pool_max_idle_per_host` | P2 | 连接池参数 |
| E7 | `config.rs:329` | `OPENAI_ERROR_BODY_MAX_BYTES = 64 * 1024` | `provider.runtime.error_body_max_bytes`（有编译期上限） | P2 | 读取非 2xx 错误体的防御上限 |
| E8 | `config.rs:331` | `OPENAI_ERROR_BODY_TIMEOUT_MS = 5_000` | `provider.runtime.error_body_timeout_ms` | P2 | 错误体读取超时 |
| E9 | `openai.rs:129`（默认 `include_usage: true`）；`openai.rs:830-835` | 默认请求 `stream_options: {include_usage: true}` | `provider.default_include_usage`（布尔，可作兼容开关） | P2 | 已是配置字段，仅为默认值来源问题 |
| E10 | `config.rs:376` | `OPENAI_PROBE_PROMPT = "Reply with the single word OK."` | 保留为产品/协议探活文案；如需 i18n 再单独评审 | P2 | 不是运行参数；改它会影响探活语义与模型行为 |
| E11 | `config.rs:34,37,40,43` | 重连：初始 500ms、上限 30s、倍数 2、最多 5 次 | `sse.retry.*`（或客户端运行时配置） | P2 | SSE 客户端（engine 的网关订阅客户端）的运维参数；服务端 `retry:` 会覆盖基数但受本地上限约束 |
| E12 | `config.rs:46`；测试 `tests/contract_validation.rs:51` | `STREAM_HEARTBEAT_INTERVAL_MS = 15_000` | 无生产消费者；建议删除或写清用途 | P2 | 当前仅存在于常量与「>0」断言，未在 production 路径使用；不能把它当实际心跳配置 |
| E13 | `config.rs:73` | `SSE_CONNECT_TIMEOUT_MS = 10_000` | `sse.connect_timeout_ms` | P2 | 与 provider 建连超时同名数值但语义不同，不要合并 |
| E14 | `config.rs:76` | `SSE_RECONNECT_JITTER_RATIO = 0.2` | `sse.retry.jitter_ratio`（0..=1 校验） | P2 | 已有校验，可配置 |
| E15 | `config.rs:28`；`client.rs:221` | `EVENT_BUFFER_CAPACITY = 256` | `sse.buffer_capacity` | P2 | 有界 mpsc 容量，背压调优 |
| E16 | `config.rs:31` | `STREAM_READ_CHUNK_BYTES = 8 * 1024` | 无生产消费者；保留或删除 | P2 | 仅常量/测试；不是实际读块大小 |
| E17 | `client.rs:223` | `strict_run_events: false`（默认宽松） | 保持默认；如暴露为配置需明确失败语义 | P2 | 严格模式会在契约载荷解析失败时断流，属行为开关 |
| E18 | `config.rs:308`；`openai.rs:907-914` | 端点后缀 `/chat/completions`；若 base_url 已以该路径结尾则不重复拼接 | **保留为协议常量**（OpenAI-compatible 协议不变量） | 保留 | 不要从 DB 任意改路径；支持其它协议应新增 provider kind/协议实现 |
| E19 | `config.rs:15,55,61`；`sse.rs:116`；`client.rs:218-219` | `MAX_EVENT_BYTES = SSE_MAX_EVENT_BYTES = SSE_MAX_FIELD_BYTES = 1 MiB` | 保留为事件/流防爆上限；字段上限必须 ≤ 事件上限 | 保留 | 契约未规定数值，是防御性上限；统一派生避免三处漂移 |
| E20 | `config.rs:18,21,333` | `MAX_ERROR_MESSAGE_BYTES = 4096`（契约）；`APPROVAL_REASON_STORAGE_BYTES = 2000`（契约落库截断）；`PROVIDER_ERROR_DETAIL_MAX_BYTES = 512` | 保留 | 保留 | 契约/防泄漏边界；不要 runtime 化 |
| E21 | `config.rs:337-343`；`openai.rs:923-926,1019-1045` | 可重试 HTTP：408/429/5xx；流内错误标记 `rate_limit/server_error/overloaded/timeout/...` | 保留 | 保留 | 上游语义分类，改变会导致重试策略与契约错误码错位 |
| E22 | `config.rs:316` | `User-Agent: chiron-engine/<CARGO_PKG_VERSION>` | 保留（编译期） | 保留 | 不应由管理员配置伪装成别的 UA |

### 3.2 store：数据库/默认值/各模块上限（24 行）

| ID | 文件:行 | 当前值 | 目标来源/键 或结论 | 优先级 | 备注 |
|---|---|---|---|---|---|
| S1 | `rust/crates/chiron-store/src/migrations.rs:12,153-155,300` | `SCHEMA_VERSION = 14`；版本推进为写死字面量 | 保留（schema 不变量） | 保留 | 升级必须加迁移并同步字面量；绝不能作为运行时配置 |
| S2 | `store.rs:2121` | `PRAGMA foreign_keys = ON` | 保留 | 保留 | 删除级联/引用完整性依赖，每个连接都要开 |
| S3 | `store.rs:2124` | 文件库尝试 `PRAGMA journal_mode = WAL`（失败忽略） | 默认保持 WAL；如暴露，仅允许枚举且审计 | P2 | 持久性/并发行为；内存库跳过。改动可能影响崩溃恢复语义 |
| S4 | `store.rs:2128` | `PRAGMA synchronous = NORMAL` | 默认保持；如暴露仅允许 `OFF/NORMAL/FULL` 白名单 | P2 | 安全/耐久边界，不宜自由文本配置 |
| S5 | `store.rs:2119` | `busy_timeout(Duration::from_secs(5))` | `storage.sqlite.busy_timeout_ms` | P1 | 纯运维参数；并发写等待，可运行时调 |
| S6 | `model.rs:44,46` | 主题列表 `chiron-light/chiron-dark`；默认 `chiron-dark` | 默认值可作部署默认 `ui.default_theme`（P2）；**列表保留为契约枚举** | P2 | 列表同时被 schema v5 CHECK、UI `ThemeName` 复制（D5）；新增主题必须迁移+改 UI，不能靠 runtime 配置临时扩列表 |
| S7 | `model.rs:48,50` | 语言列表 `zh-CN/en-US/ar`；默认 `zh-CN` | 默认值可作部署默认 `ui.default_language`（P2）；列表保留 | P2 | 同上；schema CHECK + UI `Lang` 三处同步（D5） |
| S8 | `model.rs:52`；`schema_v5.sql:11-16`；`store.rs:1838-1842` | 偏好 JSON ≤1024 字节（Rust 常量与 SQL CHECK 双写） | 保留 | 保留 | 小而定型；改值需迁移，Rust/SQL 必须同步 |
| S9 | `model.rs:8,10`；`migrations.rs:57-58` | 默认角色 `member`、默认租户 `1` | 角色默认保留；默认租户可考虑 `tenants.default_id`（若真多租户） | P2 | 与 gateway `ROLE_MEMBER`/`DEFAULT_TENANT_ID` 重复（D4）；store create/update_user 只把空白角色回落，未按角色枚举校验 |
| S10 | `model.rs:144,146`；`schema_v6.sql:65-74` | 通知分页上限 100；`detail` 500 字符（SQL CHECK 同值） | 分页可入 `pagination.notifications.max_limit`；detail 上限保留（或迁移后配置） | P2 | SQL CHECK 写死 500，runtime 提高需迁移 |
| S11 | `store.rs:333-345, 397-407, 1353-1375, 1388-1394, 1532-1544` | `list_sessions` / `list_sessions_scoped` / `list_events_after` / `list_messages` / `list_users` 接受 `limit=-1`=不限；无最大上限 | 统一分页策略（见 `pagination.*`），增加硬上限；禁止无界 | P0 | 与其余模块 `1..=100` 的严格上限不一致；可能拖垮 IPC/DB/内存 |
| S12 | `agents.rs:34-60` | 名称 100 字符、描述 1000、instructions 16 KiB、模型名 200、工具 ≤32 个且每个 ≤100、分页 1..=100/默认 20、搜索 200 字符/8 词、可见性 `private`、工具 JSON 4096、name_key 400 | 分页/搜索/内容上限可入 `limits.agent.*`、`pagination.agents.*`；可见性枚举保留 | P2 | 与 skill instructions 16KiB、provider model 200、tools 32 数值重复（D10）；schema v10 CHECK 另写部分上限 |
| S13 | `skills.rs:30-56` | 名称 64、描述 280、instructions 16 KiB、source 64、标签 ≤8 且每个 ≤32、分页 1..=100/默认 20、搜索 200/8、同时启用 ≤8、tags JSON 2048、name_key 256 | 上限入 `limits.skill.*`；`SKILL_MAX_ENABLED` 属功能限额可配置 | P2 | 部分上限未在 schema CHECK 固化，可运行时可调；但与 agent 的 16KiB 应共用策略常量 |
| S14 | `knowledge.rs:32-61` | 文档正文 32 KiB、名称/标题 200、描述 1000、来源 300、标签 8/32、分页 1..=100/默认 20、搜索 200/8、片段 240、格式 `markdown|text` | 内容/搜索/分页入 `limits.knowledge.*`；格式枚举保留 | P2 | 格式枚举与研究契约不变量；正文上限与 gateway body cap 关系见 D8 |
| S15 | `media.rs:39-55` | 允许类型 png/jpeg/webp/gif/text/plain；单文件 512 KiB；文件名 255；分页 1..=100/默认 20；storage_key 64 | 大小/分页可配置；**类型白名单保留为安全策略**（配置化需审计） | P2 | schema v12 CHECK 同步 size 等值；类型白名单与 magic bytes 校验是安全边界 |
| S16 | `memory.rs:29-43` | 内容 4000 字符、标签 ≤16 每个 ≤48、每 owner ≤500 条、分页 1..=100/默认 20、搜索 100、来源 `manual` | 可入 `limits.memory.*`（每 owner 限额、内容/分页）；来源枚举保留 | P2 | 每 owner 限额是业务限额，不是安全不变量 |
| S17 | `audit.rs:38-70` | 分页上限 100/默认 50；详情 ≤4096 字节、单字符串 ≤512 字符、字段 ≤100；管理员搜索 100；角色枚举 `owner/admin/member/readonly`（可兼容 `user`） | 分页/搜索可配置；审计大小上限与角色枚举保留 | 保留（上限）/P2（分页） | 审计证据完整性与权限枚举属安全边界；角色与 gateway 重复（D4） |
| S18 | `plugins.rs:19` | 工具偏好名 256 字符 | 保留 | 保留 | 工具名来自 engine/注册表，不是运营配置 |
| S19 | `models.rs:23-36,185` | Provider：名称 100、base URL 2048、api_key_env 名 64、模型 ≤32、单名 200、models JSON 8192、name_key 400；`id` 前缀 `prov_` | 上限可 `limits.provider.*`；api_key_env 格式保留 | P1（格式）/P2（其余上限） | 与 UI 侧 `valid_api_key_env` 重复（D6）；base URL 语义校验在 engine/gateway，store 只长度/空白，不要重复实现协议校验 |
| S20 | `models.rs:524-536` | `default_model` 为 None/空白时取模型列表第 1 项 | 保留确定性回退；默认模型值已在 DB，不需要额外运行配置 | 保留（行为） | 默认模型是 `model_providers.default_model`；不要另加隐藏默认 |
| S21 | `models.rs:462-488` | `api_key_env` 必须是大写环境变量名（`A-Z0-9_`、首字符大写或 `_`、≤64） | 保留为密钥引用格式不变量 | 保留 | 但「只允许环境变量名引用」本身是当前限制；长期应支持更安全的 credential ref（§6.2），不是放宽格式 |
| S22 | `store.rs:2517-2533` | `new_id()` = `{millis:012x}{seq:04x}`；`prov_` 加前缀 | 保留为格式/兼容不变量（不是安全随机 token） | 保留 | 可预测 ID 仅用于资源标识；不要把它当认证令牌；令牌格式在 gateway（`chiron_` 前缀、32 字节随机、7 天 TTL） |
| S23 | `model.rs:785-786, 996-1007`；`store.rs:1650-1710` | store 不解析口令哈希（不透明字符串）；token 只存摘要 + `expires_at`，由调用方给出 | 保留边界 | 保留 | Argon2id 参数（memory 19MiB、iterations 2、parallelism 1、输出 32、盐 16）在 gateway `config.rs:413-422`，属安全参数，不能迁到后台可改；store 不实现算法是正确分层 |
| S24 | `store.rs:2072-2100`；`schema_v2.sql:44-48` | `settings` 值可为任意 JSON；只有 `json_valid` CHECK，无长度上限、无 schema、无审计 | 不可直接承载运维配置；需新 API/约束 | P0 | 详见 §6、§8；当前生产代码几乎无人使用该表（测试在用） |

### 3.3 contract：契约/端点/版本（8 行，全部保留）

| ID | 文件:行 | 当前值 | 结论/优先级 | 备注 |
|---|---|---|---|---|
| C1 | `lib.rs:40-49` | 5 份 `contracts/*.json` 用 `include_str!` 编进二进制 | 保留（契约不变量） | 契约文件是生成产物，不能运行时替换 |
| C2 | `lib.rs:52-70` | 期望计数：路由 522、v1 路由 512、前端路径 197、未匹配前端路径 30、desktop 频道 65、未映射 28 | 保留 | 已与 `contracts/contract-index.json`（522/197/65/7）及 JSON 数组核验一致；仍是双源硬编码，见 D9 |
| C3 | `lib.rs:72-80, 234-244` | SSE 家族 7 个、版本仅 2 | 保留 | 与 `contracts/sse-families.json` 重复声明，见 D9 |
| C4 | `validate.rs:8-10` | 合法 HTTP 方法 9 个 | 保留（协议） | 路由校验基础，不能 runtime 增删方法 |
| C5 | `validate.rs:45-114` | 路由模板规则（`{}`、`:param`、`*`、禁止 `?/#/\\` 与空段） | 保留（契约） | 只是描述现有路由形状，不是运营策略 |
| C6 | `dto.rs:16,18` | 认证模式 `local` / `password` | 保留（协议/安全） | 模式是安全语义，不能后台配置成另一个登录方式 |
| C7 | `dto.rs:26-96` | DTO 全字段 `#[serde(default)]`、camelCase、`password_set/must_change_password/tenant_id` 显式 snake_case 及 alias | 保留（wire 兼容） | 旧字段缺省语义（如 password_set=true）是兼容契约 |
| C8 | `desktop.rs:27`；`lib.rs:206-232` | desktop 频道必须 `desktop:` 前缀；frontend 路径 `/` 起始、无空白 | 保留（协议） | 不是配置项 |

## 4. 重复与冲突（D1–D10）

| ID | 现象 | 证据 | 影响/建议 |
|---|---|---|---|
| D1 | Provider 超时与 base URL 默认值多处重复 | engine `config.rs:319-323` 10/60/120s；desktop `agent.rs:33-39` 另定义 base URL `https://api.openai.com/v1` 和 10/60/120s；CLI `provider.rs:18` 再定义 base URL；CLI 不读超时环境变量、沿用 engine 默认 | 默认值调整要改两处；desktop 与 CLI 能力不对称。建议由 engine 或统一 config crate 提供默认来源，装配层只负责注入 |
| D2 | 持久化的 `model_providers` 不能承载超时/连接池；gateway 用 `::new` 构造，丢失调优能力 | store `models.rs` 字段仅 base_url/models/default_model；gateway `provider_registry.rs:89-95` 调 `OpenAiCompatibleConfig::new` | 环境变量路径（desktop）可设超时，后台默认 Provider 路径不可设。建议 P1 在 provider 记录增加 `runtime_config`（严格 schema）或独立 `provider_runtime` 配置 |
| D3 | store 支持但运行时未消费：`max_steps` 与 agent profile 的 `model/tools` | gateway `agent.rs:831` 用默认 40；`agents.rs:17-19` 明言 model/tools 尚未接入运行链路；engine 提供 `with_max_steps` 却无人调用 | 用户看到的「Agent 配置」与实际行为不一致。P0：先决定哪些字段生效并加配置契约/校验；不要继续把未消费字段冒充可配置 |
| D4 | 角色/租户/默认值重复且校验强度不一 | store `audit.rs:60-70` 定义 `owner/admin/member/readonly/user`；gateway `config.rs:382-392` 再定义；store `model.rs:8,10` 默认 `member`/`1`；store `create_user/update_user` 仅把空白角色回落，不校验枚举 | 可通过 store 写入未知角色（schema 允许任意 TEXT）。建议角色词表保留为编译期枚举并统一来源；store 边界校验或 DB CHECK（需迁移）；不要后台配置角色枚举 |
| D5 | 主题/语言三处重复 + SQL CHECK 固化 | store `model.rs:44-50`、`schema_v5.sql:14-15`、UI `theme.rs:71-72`/`i18n.rs:23-25`；默认值当前一致（chiron-dark/zh-CN） | 新增语言/主题需同时改常量、迁移 CHECK、UI 枚举与翻译。建议单一生成源；默认值可作部署默认（P2），列表不要 runtime 化 |
| D6 | Provider 凭据引用格式重复校验 | store `models.rs:462-488` 强制大写环境变量名；UI `pages/models.rs:298-334` 另有 `valid_api_key_env`；gateway `provider_registry.rs:65` 按 env 读取 | 规则变更会漂移；凭据未配置的判断依赖实时进程环境。建议共享格式常量/校验原语；长期引入 credential ref 类型 |
| D7 | 分页策略不统一 | store 各模块上限 100/default 20（审计/管理员 50）；gateway `config.rs:437-440` 默认会话 20/上限 100；store `list_sessions/users/events/messages` 允许 `-1` 无界；agent tools ≤32 与 provider models ≤32 同数不同义 | 无界列表是内存/IPC 风险（P0）；建议 `pagination.<resource>.*` 统一默认/上限，取消无界或另设硬顶 |
| D8 | gateway 请求/内容上限与 store 持久化上限不一致 | gateway `config.rs:29` body 64KiB、`:35` 消息内容 48KiB、`max SESSION_TITLE 200`；store 无标题/正文长度校验（`schema.sql:7,21-22` 仅 TEXT）；store 知识文档 32KiB、媒体 512KiB | 可绕过 gateway 经其它写入路径把超限内容落库；或同一内容在两个入口得到不同结果。建议 store 只做 DB 级不变量/硬顶，gateway 做入口限额，二者用同一常量源并写明优先级 |
| D9 | Contract 计数/家族/版本与生成 JSON 双源 | `contracts/contract-index.json` 与 `lib.rs:52-70`；`sse-families.json` 与 `lib.rs:72-80,234` | 当前一致（已核）；任何新增路由/家族需改生成脚本输出和 Rust 常量。建议用生成/构建期校验保持同步，不要运行时改数 |
| D10 | 公共数值策略无中心常量 | 16KiB = agent instructions (`agents.rs:38`) + skill instructions (`skills.rs:34`)；200 = agent model (`agents.rs:40`) + provider model (`models.rs:31`)；32 = agent tools (`agents.rs:42`) + provider models (`models.rs:29`)；100/20 分页在 7 个模块重复；多处 Rust 常量与 schema CHECK 双写 | 单点调整容易漏改或触发 schema 升级。建议定义策略常量模块/代码生成；在引入 runtime config 前先清理重复 |

## 5. 应保留的编译期/安全不变量（及理由）

**必须保留为编译期，不应后台可改：**

1. **Schema/迁移**：`SCHEMA_VERSION=14`、v1–v14 SQL、`PRAGMA user_version` 推进字面量、所有 `CHECK`/触发器/索引。升级需迁移评审，不能由管理员开关。
2. **DB 完整性 PRAGMA**：`foreign_keys=ON`、`synchronous` 不得被任意降低到危险的 OFF/FULL 组合（如暴露只能白名单并审计）。
3. **协议/契约**：OpenAI Chat Completions 端点后缀、SSE 事件类型 15 种/terminal 3 种/审批 decision 3 种/消息 role 语义、契约端点与路由模板、SSE 家族/版本、HTTP 方法、认证模式 `local/password`、wire 字段别名。contract 整个 crate 不应读取配置。
4. **安全与防泄漏**：API key 只进 Authorization、Debug 占位符、`PROVIDER_ERROR_DETAIL_MAX_BYTES=512`、错误 message 4096、事件 1MiB、审批原因落库 2000、密钥脱敏；`api_key_env` 格式；媒体类型白名单 + magic bytes；工作区绝对路径/非根/不逃逸/符号链接拒绝/Windows 保留名/写文件需审批；工具名白名单与 tool schemas。
5. **加密/认证**：Argon2id 参数（memory 19MiB、iterations 2、parallelism 1、output 32、salt 16）必须编译期或受审计的部署安全策略；令牌格式（`chiron_` 前缀、32 字节随机、7 天 TTL）与哈希方式属于安全边界，不应作为普通后台配置项。store 不解析口令哈希是正确边界。
6. **内容硬顶**：用户/管理员可下调限额，但任何「安全/资源防爆」硬顶（事件大小、媒体/知识/instructions 字节上限、分页绝对上限、工作区读写上限、工作区路径深度）建议保留编译期上限；运行时值只能 ≤ 硬顶。由于多处以 schema CHECK 固化，修改上限需要迁移，不能悄悄配置化。
7. **默认身份语义**：`member` 角色默认、`tenant_id=1`（单租户本地部署）应保留；若将来多租户，仅「默认租户」可作为部署配置，角色词表仍编译期。
8. **构建元数据**：`openai` User-Agent 的 crate 版本。

**可迁入后台配置（运营项）：**超时/重试/退避/jitter/连接池、并发/步数/输出 token、上下文压缩阈值、工具结果长度、工作区根与限额、分页默认/上限、默认模型、provider 注册、`include_usage` 等功能兼容开关、内容上限（仅在不突破硬顶且做好迁移时）、`busy_timeout`、日志/审计采样等。默认主题/语言可作为**部署默认**，用户偏好仍走 `user_preferences`。

## 6. 配置持久化建议

### 6.1 现有能力适配度

| 现有能力 | 位置 | 适合承载 | 现状缺口/风险 |
|---|---|---|---|
| `settings` | `schema_v2.sql:44-48`；`store.rs:2066-2114` | 仅适合过渡的、已加 schema 的全局部署配置；不建议直接放密钥或未验证 JSON | 无值大小上限；无逐 key schema/类型；无审计；无 revision/CAS；无 cache/invalidation；全局无租户作用域。写入只检查 key 非空白，任意 JSON（包括数组/null）可存 |
| `user_preferences` | `schema_v5.sql`；`model.rs:89-130`；`store.rs:1805-1853` | 用户级 UI 偏好（主题/语言），严格枚举+1024B 上限 | 模式很好，但不应扩成通用运维配置；字段 `deny_unknown_fields` 有助防止滥用 |
| `model_providers` | `schema_v14.sql`；`models.rs` | 部署级 provider 注册、base URL、模型列表、默认模型、凭据环境变量引用、启用/默认标记 | 无超时/连接池/request 参数/探活超时/功能开关；凭据仍依赖进程 env；无配置 revision/审计；与旧 env provider 并存（回退路径，范围外） |
| `agents` | schema v10 / `agents.rs` | 用户自建 agent 名称、指令、model、tools（未接入）等 | model/tools 当前未生效；没有 max_steps/temperature 等运行参数；不要把角色/安全参数放进来 |

### 6.2 建议的持久化分层

1. **部署级运维配置**（P0 基础设施）：新增类型化 API/表（或先给 `settings` 加严格约束）：
   - 命名空间：`deploy.provider.*`、`deploy.agent.*`、`deploy.workspace.*`、`deploy.storage.*`、`deploy.pagination.*`、`deploy.ui.*`。
   - 每 key 的 JSON schema 与默认值、版本号、允许的优先级、最大字节数；写入前由注册表校验；未知 key 拒绝或明确忽略策略。
   - 写入必须记录审计事件（actor、key、old/new 摘要、revision、时间）；旧值/新值不得包含密钥值。
   - 提供 `get_effective_config()`（解析 DB + 默认 + 硬顶校验）与 change/revision 模型；可选 CAS 防并发覆盖。
   - 提供缓存版本/失效通知；gateway 每次 turn 取快照而非边读边变（同一 turn 使用固定配置）。
2. **Provider 级运行配置**：给 `model_providers` 增加严格 schema 的 `runtime_config`（JSON 或列）：`connect_timeout_ms`、`response_timeout_ms`、`idle_timeout_ms`、`pool_*`、`include_usage`、`max_output_tokens`、`temperature`/`top_p`（白名单）、`probe_timeout_ms`。没有设置时使用部署默认。不要允许任意上游字段进 JSON；不得存密钥值。
3. **用户偏好**：继续 `user_preferences`（主题/语言）；不要把它当部署配置。
4. **密钥/凭据**：短期保留 `api_key_env`，但 P1 设计 `credential_ref` 类型（如 `env:NAME` / `keyring:<service>` / `file:<path>`，按平台能力实现）；后台仍只存引用，不存值。认证算法参数不可随引用可调。
5. **Per-agent/turn 覆盖**：仅在确认消费后，给 `agents` 加 `max_steps` 等白名单字段并校验 ≤ 硬顶；否则不要暴露看似生效的 UI。

### 6.3 缺少的通用配置读写 API（明确清单）

- 无「配置注册表/键 schema」API：无法回答允许哪些 key、类型、默认、上限、版本；`settings` 只能任意 JSON 读写。
- 无「有效配置解析」API：没有 DB 值 → 默认 → 硬顶、per-provider/per-agent 覆盖、旧 env 回退的优先级解析。
- 无「值大小/类型上限」在 `settings`；仅 `json_valid`。缺 `max_bytes`、数组/深度上限。
- 无 revision/CAS/乐观并发；无 `updated_by`；无变更审计（`audit_events` 不记录 settings 变更）。
- 无配置缓存/热更新/失效通知；仅在 `get_setting` 直接查表。Provider 由 gateway 每 turn 解析（`provider_registry.rs:113-128`），没有版本一致性保证。
- 无 key 命名空间/租户/部署边界：`settings` 全局，无 `tenant_id`；多租户时无法限定。
- 无批量/快照读取（如一次取全部 namespace 用于 turn）。
- 无 schema migration 工具管理配置数据（配置键升级/废弃键清理）。
- 无 secret/provider 抽象的通用引用 API（仅 `api_key_env` 特例）。

## 7. 目标配置键、来源与优先级建议

### 7.1 来源与优先级（建议写进配置契约）

有效值按以下顺序解析，任何来源都必须先过同一验证器：

1. **编译期不变量/硬顶**（不可覆盖，最终校验）；
2. **请求/turn/agent 明确覆盖**（必须属于白名单且 ≤ 硬顶；例如未来 per-agent `max_steps`、单 provider `runtime_config`）；
3. **部署运维配置**（DB 的 `deploy.*`，`settings`/新表；仅允许注册的 key）；
4. **旧环境变量回退**（过渡期，仅 `workspace_root` 与 provider 装配层变量；deprecated + 日志一次，且不得高于硬顶）；
5. **编译期默认值**（最低）。

说明：用户偏好只参与 UI 主题/语言，不参与安全/运行参数；`schema`、契约端点、角色/协议枚举不是「来源」，不可出现在任何一层。客户端/接口传入的覆盖值不得反而写出到部署配置。

### 7.2 目标键示例（命名规范）

- Provider：`deploy.provider.runtime.{connect_timeout_ms,response_timeout_ms,idle_timeout_ms,pool_idle_timeout_ms,pool_max_idle_per_host,error_body_max_bytes,error_body_timeout_ms,probe_timeout_ms}`；`deploy.provider.defaults.{include_usage,max_output_tokens,temperature,top_p}`；per-provider 覆盖走 provider 记录 `runtime_config`，优先级 2。
- Agent：`deploy.agent.max_steps`、`deploy.agent.turn_timeout_ms`（属 gateway 实际执行层）、`deploy.agent.max_concurrent_turns`、`deploy.agent.tool_result_max_bytes`、`deploy.agent.context.max_input_tokens`、`deploy.agent.context.compaction_threshold_tokens`（若实现 compaction）；per-agent 覆盖仅白名单字段。
- Workspace：`deploy.workspace.root`、`deploy.workspace.list.default_depth/max_depth/default_limit/max_limit/max_result_bytes`、`deploy.workspace.read.max_bytes`、`deploy.workspace.write.max_bytes`、`deploy.workspace.quota.max_files`、`deploy.workspace.quota.allowed_extensions`（新增能力）。路径/大小硬顶校验保留。
- Storage：`deploy.storage.sqlite.busy_timeout_ms`、可选 `journal_mode`/`synchronous`/`cache_size_kib`（枚举白名单 + 审计）；`deploy.storage.workspace_dir` 与 media root 若由装配层管理不在 store 内落库。
- 分页/内容限额：`deploy.pagination.<resource>.{default_limit,max_limit}`，`deploy.limits.<resource>.<field>`；绝对硬顶保留在代码。
- UI 默认：`deploy.ui.default_theme`、`deploy.ui.default_language`（只影响无用户偏好时的默认；列表仍是契约枚举）。
- 认证（范围外参照）：`deploy.auth.token_ttl_seconds` 可作为受审计的运维项，但 Argon2id 参数、令牌随机字节/格式应保持编译期。

### 7.3 迁移批次

- **批次 0（P0，先建基础）**：
  1. 定义运行时配置注册表契约（key、类型、默认、硬顶、版本号）与验证器；
  2. 为 `settings` 或新配置表补 schema/大小上限/审计/revision/CAS/缓存失效语义，提供类型化读写 API；
  3. `CHIRON_WORKSPACE_ROOT` 改由 `deploy.workspace.root` 读取（env 作过渡回退）；
  4. `agent.max_steps` 通过配置注入 `AgentRuntime::with_max_steps`，并处理 gateway 当前硬默认；明确 agent profile 哪些字段生效；
  5. 给 store 的 `list_sessions/users/events/messages` 加绝对上限或禁用 `-1`（统一分页 API）。
- **批次 1（P1，schema v15 迁移）**：
  1. `model_providers` 增加 `runtime_config`（严格 schema）与可配置超时/连接池/`include_usage`；provider 构造消费它；
  2. 密钥引用抽象 `credential_ref`（先 env 兼容），后台仍不存明文；
  3. `workspace.read/write/list/result` 限额与 `storage.sqlite.busy_timeout_ms` 改运行配置（低于硬顶）；
  4. 提供部署配置批量快照 + 按 turn 固定快照 + 缓存/失效；审计写入。
- **批次 2（P1/P2）**：
  1. Provider request 参数（`max_output_tokens`、temperature、top_p）白名单配置；现有 `openai.rs:824-840` 目前**完全没有**这些字段；
  2. Agent 工具结果截断、上下文/压缩阈值（若实现）、并发与 turn 超时；
  3. 分页默认/上限统一为配置；内容上限在不突破硬顶时配置化（注意 schema CHECK 需迁移）。
- **批次 3（P2）**：
  1. 默认主题/语言作部署默认；列表仍编译期枚举；
  2. storage PRAGMA 的枚举化调优（可选）；
  3. 清理重复常量（agent/skill instruction、model、pagination、SSE 派生上限）为单一来源/生成代码；可选 dev 开关（如 `include_usage`）纳入 provider runtime 配置；
  4. 契约常量生成同步（C2/D9），保持运行时不可变。

## 8. 缺口（缺失的配置能力，G1–G10）

| ID | 缺口 | 证据/影响 | 建议 |
|---|---|---|---|
| G1 | Provider 请求没有最大输出 token/采样参数 | `openai.rs:824-840` 只写 model/messages/stream/stream_options/tools，无 `max_tokens`/`temperature`/`top_p` | 加入受 schema 校验的 provider request 配置（白名单），默认值显式化；不要任意透传 |
| G2 | 无上下文上限/压缩阈值实现 | engine/store 内未发现 compaction 逻辑或阈值（仅契约有 compaction 事件类型） | 规划 `agent.context.*`，在 gateway/engine 实现前不要假装可配置；阈值放部署默认/按模型配置 |
| G3 | 工具结果没有长度上限/截断策略 | `runtime.rs:595-608` 直接发出完整 tool_result；`handle_tool_call` 返回完整内容；仅错误文案按 4096 截断（`runtime.rs:640-648`） | 增加 `agent.tool_result_max_bytes` 与截断策略（模型可见内容、事件、落库三者一致），并保留硬顶 |
| G4 | 工作区无总文件数配额、无扩展名白名单/大小总配额 | 只有列举 depth/limit/结果字节、单文件读/写大小（`workspace.rs:45-58`）；无 total files/extension 过滤 | 新增 `workspace.quota.max_files`、`allowed_extensions`（默认空=不限），但路径/逃逸/硬顶不放松 |
| G5 | store 无会话标题/消息正文长度上限 | `schema.sql:7,21-22` TEXT 无 CHECK；gateway 有 `SESSION_TITLE_MAX_CHARS=200`、`MESSAGE_CONTENT_MAX_BYTES=48KiB` | 将入口限制与 DB 硬顶收口到统一策略；避免 store 可写入 gateway 拒绝的数据 |
| G6 | 消息 role 词汇未校验 | `store.rs:630-636, 692-698` 只禁止空白，允许任意角色；provider/role 枚举在 engine 是编译期 | 保留角色为编译期词表并在 store 边界校验；不要后台可配角色 |
| G7 | `settings` 无 key 白名单/schema/大小上限 | `schema_v2.sql:44-48` 仅 `json_valid`；`store.rs:2075-2094` 任意 JSON；无审计 | 先修配置 API（批次 0）；禁止用裸 `settings` 存 provider 密钥或未验证运行参数 |
| G8 | 无配置 revision/审计/热更新 API | `store.rs` 只有 get/set/delete/list；无 updated_by、无 CAS、无缓存失效；审计模块没有 settings 变更事件 | 加 `revision`、`updated_by`、审计事件、快照/缓存失效/批量读取 |
| G9 | `model_providers` 无运行时参数 | 见 D2；gateway 以默认超时构造 | 增加 `runtime_config` 与默认合并；provider 探活是否有超时？gateway 有 `MODELS_PROBE_TIMEOUT_SECS=10`（范围外）也应统一来源 |
| G10 | 无工具执行超时/并发限制（engine 内） | runtime 的 `tool.execute` 只受取消 select 约束（`runtime.rs:421-425`），无自身超时；并发仅靠每 turn 顺序执行；tool 数量由注册表决定 | 超时/并发放 gateway 的 turn 执行层或 runtime 配置；需要明确取消后的工具副作用语义 |

另：**API 版本**在 OpenAI-compatible 路径中未实现（`openai.rs:210-214` 明确拒绝 query，因此不支持 Azure `api-version`）；这是协议范围限制而非遗漏配置，若需支持应新增 provider 协议/实现，不要把它塞进 base_url query 配置。

## 9. Top 10（按影响排序）

| 排名 | 项 | 优先级 | 动作 |
|---|---|---|---|
| 1 | 类型化运行时配置基础（schema/大小上限/审计/revision/CAS/缓存） | **P0** | 先修 `settings`/新表与 API，再谈后台可配；否则禁止把任意 JSON 写入 `settings` 当运维配置 |
| 2 | `CHIRON_WORKSPACE_ROOT` 去进程 env 化 | **P0** | 改 `deploy.workspace.root`，env 过渡回退；保留所有路径安全校验 |
| 3 | `agent.max_steps` 可配置并真正接线 | **P0** | 部署/per-agent 白名单配置 → `AgentRuntime::with_max_steps`；同步决定 agent profile `model/tools` 是否生效 |
| 4 | Provider 运行时参数进入 `model_providers`（超时/连接池/`include_usage`） | **P0/P1** | 批次 1 schema 迁移；消除 D2 环境变量与 DB 路径能力不一致 |
| 5 | 统一分页策略，消除 store 无界查询 | **P0** | `list_sessions/users/events/messages` 上限；`pagination.*` 单一来源 |
| 6 | Provider 请求参数（最大输出 token/temperature/top_p） | **P1** | 白名单配置；G1 |
| 7 | 工具结果长度与上下文/压缩阈值 | **P1** | `agent.tool_result_max_bytes`、`agent.context.*`；G2/G3 |
| 8 | 工作区限额运行配置化（读/写/列举/结果字节；总配额/扩展名新增） | **P1** | 低于编译期硬顶；G4 |
| 9 | 凭据引用与密钥最小 env 化 | **P1** | `credential_ref`（env 兼容 → keyring/secret），后台仍只存引用；Argon2/令牌格式不迁 |
| 10 | 清理重复/冲突（provider 默认超时、角色/租户、locale/theme、schema CHECK 双写、契约计数双源） | **P1/P2** | 单一常量源/生成同步；D1/D4/D5/D9/D10；先清理再配置化以避免漂移 |

## 10. 计数口径与数字

- **范围生产环境变量读取：1 个**（`CHIRON_WORKSPACE_ROOT`，engine）；**编译期环境宏：1 个**（`CARGO_PKG_VERSION`）。store/contract 为 0。
- **范围外装配层 Provider 环境变量名：6 个**（desktop 读取：API_KEY、MODEL、BASE_URL、CONNECT/RESPONSE/IDLE 超时；CLI 复用前 3 个），不计入范围合计。
- **硬编码项表：54 行**（engine 22、store 24、contract 8；部分行合并多个常量，实际常量数多于行数）。
- **缺口：10 项**（G1–G10）。
- **重复/冲突：10 项**（D1–D10）。
- **Top 10 中 P0 标记 5 项**（排名 1–5，其中第 4 项为 P0/P1 过渡）、P1 为主 5 项；其余内容项按批次 P1/P2。
- 本报告未列任何凭据值；测试中的示例 key/hash 均为夹具，未纳入生产问题。
