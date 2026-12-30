# Chiron 桌面端与平台层硬编码配置审计

> 审计快照：`gpui-kit`，`HEAD = 1068f37`，包含当前工作树中尚未提交的 `rust/crates/chiron-desktop/src/main.rs` 与 `rust/crates/chiron-platform/src/single_instance.rs` 变更。
> 方式：只读阅读与 `git grep`，未启动浏览器/CUA，未运行 cargo，未修改代码，未 commit，未读取或打印 `.env` 或真实凭据。测试夹具不计为生产问题。
> 本文是审计建议，所有“建议新增配置键”均未实现。

## 一、范围与结论

### 1.1 范围

- 必读：`rust/crates/chiron-desktop/src/{config.rs,main.rs,runtime.rs,agent.rs,ui_runtime.rs}`。
- 平台层：`rust/crates/chiron-platform/src/{lib.rs,paths.rs,secret.rs,single_instance.rs,url_policy.rs}`。
- 元数据：上述两个 crate 的 `Cargo.toml`；版本号来自 `rust/Cargo.toml` 的 workspace package。
- 为确认实际生效值，只读追踪了桌面入口直接调用的相关实现：`chiron-gateway` 的 tracing 初始化、网关 `Config::default()`/两个环境钩子、`chiron-engine` 的工作区解析与 Provider 超时、`chiron-client` 的 URL/超时/重连默认值、`chiron-store` 的 `settings`/Provider 表，以及现有 DPAPI 类型。未把其他 crate 的全部环境变量算作桌面的环境变量。
- 测试均为各模块内联测试；两个 crate 没有独立 `tests/`。测试中的临时路径、固定测试 PID、测试端口与测试超时未作为生产硬编码统计。

### 1.2 结论摘要

1. **桌面正常启动实际受 13 个 `CHIRON_*` 环境变量影响**：10 个直接读取，3 个通过桌面调用的网关/工作区函数间接读取。另依赖 Windows 标准的 `APPDATA`、`HOME`（及 `env::temp_dir()` 的底层环境）完成路径回退。
2. **`CHIRON_API_BASE_URL` 与 `config.json` 的 `api_base_url` 目前是“有字段、无行为”**。客户端始终使用内嵌网关实际绑定的 `http://127.0.0.1:<临时端口>`；默认值 `http://127.0.0.1:8000` 也不是实际端口。该字段只被 `starts_with` 检查，既未接入 Remote，也没有 HTTPS/非回环/SSRF 约束。
3. **没有一个统一、可写、可校验、可通知的桌面配置层**。`Config` 只有两个字段，启动时读一次，没有生产写入路径，也没有版本号；网关、Agent、工作区、Market、Media 各自在启动不同阶段读环境。SQLite 的 `settings` 表和 DPAPI 存储已经存在，但桌面配置没有使用它们。
4. **当前 Agent 的运行配置完全依赖环境**；更新一些的模型 Provider 注册表虽进数据库，但凭据仍只引用“环境变量名”。因此把 `CHIRON_OPENAI_*` 移进 DB 并不能自动得到零环境变量或安全凭据，还要补凭据存储与超时字段。
5. **新单实例恢复逻辑中的路径、文件名、时间、大小均为安全/协议常量，不应做成用户配置**。但 `.guard` 是刻意永不删除的持久旁路文件：正常退出、崩溃恢复后它仍留在 `locks/`，这是运行中的锁协议状态，不是普通缓存。
6. **当前没有文件日志、轮转、崩溃转储、桌面 updater、TLS 自定义信任、客户端证书或代理配置**。日志固定为控制台 INFO；Rust 代码中出现的 `chiron-updater` 只是单实例测试名，不代表已有 updater。

### 1.3 环境变量减少目标

- 生产 Windows 桌面正常使用所需的应用自定义环境变量：**13 → 0**。
- 测试/开发覆盖继续使用现有依赖注入接口（如 `Config::load_from_lookup`、`mode_from_lookup`），不读进程环境。
- 如必须保留多配置目录的运维逃生口，最多保留 **1 个可选的启动定位参数**（推荐用显式 CLI/快捷方式参数，而不是环境变量），只负责选择配置目录/剖面，不承载业务设置。它是可选的 0/1，不是启动必需项。
- 模型 Provider 注册表中任意名称的凭据环境引用不计入上述 13 个，但它是另一条环境依赖路径，生产桌面应改为 DPAPI 引用后才算真正最小化。

## 二、环境变量与配置字段清单

### 2.1 桌面直接读取的 10 个变量

| 变量 | 读取位置 | 默认值、约束与语义 | 优先级与读取时机 | 建议去向 |
|---|---|---|---|---|
| `CHIRON_CONFIG_PATH` | `desktop/src/config.rs:15,188-198` | 非空；必须是绝对路径且不能含 `..`；其父目录同时被当作数据目录 | 路径选择的最高优先级；`Config::load()` 在契约校验、数据目录创建、单实例锁之前读取一次 | 生产不再需要；多剖面改由启动参数选择，或不提供运行时切换 |
| `CHIRON_DATA_DIR` | `desktop/src/config.rs:16,208-210` | 值非空时使用 `<值>/config.json`；最终仍经过绝对路径、`..` 校验 | 低于 `CHIRON_CONFIG_PATH`；高于 `APPDATA`；仅用于构造默认配置路径 | 删除；数据根由固定 Known Folder/产品布局决定 |
| `CHIRON_API_BASE_URL` | `desktop/src/config.rs:17,134-149` | 默认 `http://127.0.0.1:8000`；空/空白被忽略；仅去除首尾空白后做 `http://` 或 `https://` 前缀检查 | 覆盖 `config.json` 同名值；启动时读取一次；**之后没有消费者**，实际连接内嵌网关临时端口（`main.rs:223-228`） | 删除该误导字段；Remote 另设明确 key，不复用此名 |
| `CHIRON_REQUEST_TIMEOUT_SECS` | `desktop/src/config.rs:18,141-147`；消费于 `main.rs:137,223-228` | 默认 30 秒；合法范围 1–600；非整数或越界直接使桌面启动失败 | 覆盖配置文件值；在 Agent/网关初始化前读取 | `settings.connection.request_timeout_secs`（默认 30、保留编译期上下界） |
| `CHIRON_OPENAI_API_KEY` | `desktop/src/agent.rs:21,128-143`；由 `runtime.rs:155-156` 调用 | 与模型同时非空才启用 Agent；不进入 `Config`、不写配置文件；`Debug` 脱敏 | 仅环境；启动内嵌服务前读取；缺失只禁用 Agent（turns 返回 503） | Provider 凭据的 `secret_ref`，明文存入 DPAPI；`agent.default_provider_id` 选择记录 |
| `CHIRON_OPENAI_MODEL` | `desktop/src/agent.rs:23,128-143` | 必填（与 key 成对）；去除首尾空白后非空 | 仅环境；启动内嵌服务前读取 | Provider 记录的 `default_model`/默认模型设置 |
| `CHIRON_OPENAI_BASE_URL` | `desktop/src/agent.rs:25,144-145` | 默认 `https://api.openai.com/v1`；经 engine 校验（协议、host、不得内嵌凭据/查询等） | 仅环境；可选 | Provider 记录的 `base_url`；保留引擎校验 |
| `CHIRON_OPENAI_CONNECT_TIMEOUT_SECS` | `desktop/src/agent.rs:27,146-153,191-206` | 默认 10 秒；必须为正整数；非法使 Agent 降级为 Disabled | 仅环境；可选 | Provider 记录/Agent 高级设置的 `connect_timeout_secs` |
| `CHIRON_OPENAI_RESPONSE_TIMEOUT_SECS` | `desktop/src/agent.rs:29,154-161` | 默认 60 秒；为正整数；非法禁用 Agent | 仅环境；可选 | Provider 记录/Agent 高级设置的 `response_timeout_secs` |
| `CHIRON_OPENAI_IDLE_TIMEOUT_SECS` | `desktop/src/agent.rs:31,162-166` | 默认 120 秒；为正整数；非法禁用 Agent | 仅环境；可选 | Provider 记录/Agent 高级设置的 `idle_timeout_secs` |

### 2.2 桌面经依赖函数间接读取的 3 个变量

| 变量 | 实际读取链 | 默认值/约束 | 读取时机 | 建议去向 |
|---|---|---|---|---|
| `CHIRON_WORKSPACE_ROOT` | `desktop/src/runtime.rs:330-338` → `engine/src/workspace.rs:34,528-530` | 未设置或空白时为 `<data_dir>/workspace`；必须是绝对路径且不能是文件系统根；不存在会创建 | 服务线程内、打开 SQLite 之前；成功后同时注入 Agent 文件工具与鉴权工作区 API | `settings.workspace.root`，默认仍为 `<data_root>/workspace`；路径校验保留 |
| `CHIRON_GATEWAY_MARKET_INDEX` | `desktop/src/runtime.rs:270-275` → `gateway/src/config.rs:669-674` | 默认 `None`；必须是绝对路径，长度 ≤4096 字节；不合法则本地服务启动失败 | SQLite 打开/迁移并绑定监听后、`AppState` 创建前 | `settings.deployment.market_index_path`；部署级、管理员可改，不来自客户端 |
| `CHIRON_GATEWAY_MEDIA_ROOT` | `desktop/src/runtime.rs:276-277` → `gateway/src/config.rs:682-687` | 默认 `None`，未配置时 Media 能力 fail-closed（`/v1/media*` 返回失败）；必须为绝对路径、≤4096 字节 | 同上；不合法则服务启动失败 | `settings.deployment.media_root_path`；部署级路径 |

注意：桌面只显式调用上述两个网关钩子，先覆盖 `bind_addr`，再从 `Config::default()` 补其余字段（`runtime.rs:270-277`）。网关虽定义了 `CHIRON_GATEWAY_BIND_ADDR`、CORS、超时、`LOCAL_BOOTSTRAP` 等变量和 `Config::from_env()`，但**桌面不调用 `from_env()`**，所以这些不是当前桌面生效的环境变量，不能按名称数量误算。

### 2.3 OS 环境与第三方配置入口

- 桌面默认路径链：`%APPDATA%` → `%HOME%` → `env::temp_dir()`，再拼 `Chiron/config.json`（`desktop/src/config.rs:204-217`）。`env::temp_dir()` 的底层 Windows 环境变量不在桌面代码中直接命名。
- 平台路径函数：Windows 只认 `APPDATA`，缺失即返回 `DataDirUnavailable`；其他平台用 `XDG_DATA_HOME` → `HOME/.local/share/chiron`（`platform/src/paths.rs:34-80`）。Windows 目录名是 `Chiron`，非 Windows 是 `chiron`。
- 桌面/平台自身没有 `HTTP_PROXY`、`HTTPS_PROXY`、`NO_PROXY` 等代理变量读取。当前内嵌网关客户端反而显式禁用系统代理（`client/src/http.rs:84-89`）。引擎 Provider 的 reqwest 构建代码未显式设置代理策略；本次未把第三方库隐式吸收的环境变量算入产品配置，也不应把它们当作可审计的产品设置入口。
- 模型 Provider 注册表的 `api_key_env` 是可变的“环境变量名引用”，不是固定变量清单；UI 明确提示修改环境后需重启网关（`ui/src/pages/models.rs:8-11,1056`）。这条路径将来会成为新的隐式环境依赖，见 §四。

### 2.4 `config.json` 字段与优先级

| 字段 | 默认 | 环境覆盖 | 校验 | 实际消费者 | 结论 |
|---|---|---|---|---|---|
| `api_base_url: String` | `http://127.0.0.1:8000` | `CHIRON_API_BASE_URL` 非空时覆盖 | 仅大小写敏感的 `starts_with("http://")` 或 `starts_with("https://")`（`config.rs:151-156`） | 无；真实客户端使用内嵌 `ServiceInfo::base_url()`（`main.rs:223-228`） | 生产配置中的死字段；不要按下划线字面理解 |
| `request_timeout_secs: u64` | 30 | `CHIRON_REQUEST_TIMEOUT_SECS` 非空时覆盖 | 1–600（`config.rs:22-24,157-160`） | 内嵌网关 `ClientConfig::with_request_timeout`（`main.rs:137,223-228`） | 应迁入有类型的运行设置 |

解析行为（`desktop/src/config.rs:34-39,108-163`）：

- 文件不存在 → 全默认；JSON 解析失败 → 将原文件改名为 `config.corrupt-<unix秒>-<pid>.json`，记录错误后使用默认值；读 I/O 错误或字段校验失败 → 启动失败。
- `#[serde(default)]` 且无 `deny_unknown_fields`：缺失字段取默认，未知字段静默忽略，也没有 schema/version 字段。
- 顺序是“文件/默认值 → 两个环境覆盖 → 整体校验”。`CHIRON_CONFIG_PATH` 只选择文件与数据目录；`CHIRON_DATA_DIR` 只参与路径选择，不能覆盖文件内字段。
- `save_to` 是生产死代码（仅有 `#[allow(dead_code)]` 和测试调用，`config.rs:165-185`）；桌面没有 CLI 参数解析，也没有自动探测多个项目目录的逻辑。
- 启动时读取一次，没有配置文件监视、热加载或后台设置接口。

### 2.5 启动时序（谁在什么时候读）

1. `chiron_gateway::init_tracing()`：固定 INFO，输出到进程控制台（`main.rs:27`；`gateway/src/server.rs:15-20`）。
2. `Config::load()`：路径变量、可选配置文件、URL/请求超时变量（`main.rs:29-35`）；在单实例锁之前。
3. 契约 bundle 校验（`main.rs:36-40`）。
4. 从配置路径父目录派生并创建数据目录（`main.rs:42-60`）。
5. 获取/恢复单实例锁（`main.rs:62-110`）。
6. 创建 UI 网络 Tokio runtime（`main.rs:114-120`）。
7. `ServiceRuntime::start` 先解析 Agent 环境并捕获为 `AgentMode`，再启动服务线程（`main.rs:122`；`runtime.rs:153-205`）。
8. 服务线程先解析工作区，再打开/迁移 SQLite，绑定 `127.0.0.1:0`，读取 Market/Media 环境并构造路由，之后才标记 Ready（`runtime.rs:237-290`）。
9. 主线程最多等 10 秒（`main.rs:187-201`）；另一个日志线程同样最多等 10 秒并单独探测健康（`main.rs:257-274`）。主线程超时或失败后永久以无 client 的静态 shell 启动。
10. UI 窗口标题固定为 `APP_NAME`，初始主题/语言固定为 `ChironDark`/`ZhCn`（`main.rs:154-168`）。

## 三、硬编码项表

“当前可调”只描述当前生产路径，不表示值应该可调。目标来源中的键均为建议，尚未实现。

### 3.1 身份、路径、启动策略

| 文件:行 | 当前值/行为 | 当前可调 | 目标来源/建议键 | 优先级 |
|---|---|---|---|---|
| `desktop/src/config.rs:12`；`main.rs:154-158` | 应用名与窗口标题 `Chiron` | 否 | 编译期产品标识；保持常量，不做用户设置 | 保留 |
| `desktop/src/config.rs:13-14,200-217` | 配置文件名 `config.json`；数据目录名 `Chiron`；`APPDATA → HOME → TEMP` 回退 | 仅路径环境/路径注入 | 单一固定产品布局；用 Windows Known Folder 替代环境回退；`CHIRON_DATA_DIR` 不变成运行设置 | P1 |
| `rust/Cargo.toml:17-19`；`desktop/Cargo.toml:2-4` | workspace/包版本 `0.1.0`，桌面继承 | 编译期 | 构建元数据固定；未来显示/updater 读取版本，不做运行时可改字段 | 保留 |
| `desktop/src/config.rs:25-26,232-247` | 损坏配置 `config.corrupt-<秒>-<pid>.json`；临时文件 `<name>.<pid>.<纳秒>.tmp` | 否 | 文件格式/原子写实现常量 | 保留 |
| `main.rs:23,231-236` | 单实例名 `chiron-desktop`；实际目录为 `<data_dir>/locks` | 否 | 产品身份/锁协议常量 | 保留 |
| `runtime.rs:18,244` | SQLite 文件 `chiron.db`，位于数据目录 | 否 | 存储布局常量；改名需要迁移，不交给用户配置 | 保留 |
| `main.rs:24,187-201,257-274` | 本地服务就绪等待 10 秒；主线程和日志线程各一份；超时后静态 shell 不重连 | 否 | `settings.startup.service_ready_timeout_secs` + 重试/呈现策略；仅首期超时可配置，超时后的恢复行为需要产品处理 | P1（生产可用性为 P0） |
| `desktop/src/ui_runtime.rs:14-15,24-29` | UI 网络 worker 2 个，线程名 `chiron-ui-net` | 否 | 资源/诊断常量；首期保留，不要增加用户配置 | 保留/内部优化 |
| `engine/src/workspace.rs:34-36,492-530` | 工作区默认目录 `workspace`；Windows 环境覆盖优先 | 仅环境 | `settings.workspace.root`；默认由数据根派生，路径校验保持 | P1 |
| `desktop/src/main.rs:36-40` | 契约 bundle 缺失/非法直接退出 | 否 | 安全/完整性不变量，保持启动失败 | 保留 |
| 当前无日志文件/转储 | 仅控制台 INFO；无日志目录、轮转、保留、崩溃处理器/转储 | 无配置 | `settings.logging.*`、`settings.diagnostics.crash_dumps`；日志位置固定在数据根下并由产品展示 | P1 |

### 3.2 本地服务、线程与超时

| 文件:行 | 当前值/行为 | 当前可调 | 目标来源/建议键 | 优先级 |
|---|---|---|---|---|
| `runtime.rs:20-24` | 线程名 `chiron-service`；服务 worker 2 个；健康探测 5 秒；优雅关闭 3 秒；绑定 `127.0.0.1:0`（临时端口） | 否 | 线程/worker/关闭常量与本地安全绑定保留；`startup.health_probe_timeout_secs` 可选但无需暴露给普通用户；本地网关地址不配置 | 保留 |
| `runtime.rs:246-250` | Tokio 网关线程名 `chiron-gateway`；2 个 worker | 否 | 诊断/资源常量；可后续按基准自动调优 | 保留/内部优化 |
| `runtime.rs:261-267` | 只监听回环，并在绑定后再次拒绝非回环地址 | 否 | 安全不变量；不能由普通设置放开；若未来确实要对外提供网关，应另立受控网络功能并强制非回环关闭本地免口令引导 | 保留 |
| `runtime.rs:301-313` | 收到关闭后最多等待 3 秒活跃连接 | 否 | 本地服务关闭策略常量；3 秒不成为用户可调项 | 保留 |
| `runtime.rs:214-228` | 关闭时调用无期限的 `thread.join()`；只在日志记录 panic；3 秒 grace 不约束迁移阶段或卡死线程 | 否 | 生命周期/关闭期限策略，不应靠环境；建议有总关闭期限并记录残留（实现属后续工作） | P1 |
| `runtime.rs:257-290` | 创建 runtime、打开/迁移 SQLite、绑定端口后才 Ready；迁移可耗尽 10 秒启动预算 | 否 | 启动顺序与 `startup.*` 策略 | P1 |
| `runtime.rs:413-433` | TCP 健康探测目标 `/healthz`、5 秒连接/读写、状态必须 HTTP 200 且包含 `"status":"ok"` | 否 | 健康协议常量；路径/状态词来自网关编译期常量 | 保留 |
| `desktop/src/config.rs:22-24,157-160` | 单纯请求超时默认 30，范围 1–600 | 是（env/文件） | `settings.connection.request_timeout_secs`；最小/最大值继续保持编译期 | P1 |

### 3.3 Agent 与 Provider

| 文件:行 | 当前值/行为 | 当前可调 | 目标来源/建议键 | 优先级 |
|---|---|---|---|---|
| `agent.rs:32-39` | Provider 缺省 `https://api.openai.com/v1`；连接 10 秒、响应头 60 秒、流空闲 120 秒 | 仅环境/默认 | Provider 记录或 Agent 高级设置；默认值可保留为创建 Provider 的默认，不再由进程环境决定 | P1 |
| `agent.rs:21-31,128-166` | API key 与 model 必须同时提供；非法 URL/超时/密钥格式只禁用 Agent，不使桌面退出 | 是（仅环境） | 有类型的 Provider 解析；保存/加载时给出可操作错误；密钥不入普通设置或日志 | P1（Secret 为 P0） |
| `agent.rs:33,168-182` | Provider 配置在启动时冻结，运行中改环境不会生效 | 是（仅重启） | 设置服务更新后按需重建；先明确哪些字段需重启 | P1 |
| `agent.rs:41,91-102` | 密钥显示为 `[REDACTED]` | 否 | 日志/调试脱敏不变量 | 保留 |
| `agent.rs:3-12`；`runtime.rs:397-409` | 桌面把环境 Agent 注入网关；现有模型 Provider 注册表若有启用默认记录则优先，否则回退旧环境 Provider | 部分经 DB UI | 改由统一 Provider 设置决定；生产桌面移除旧环境回退，避免双权威 | P0/P1 |

### 3.4 网络、TLS、代理、重连与更新

| 文件:行 | 当前值/行为 | 当前可调 | 目标来源/建议键 | 优先级 |
|---|---|---|---|---|
| `config.rs:21,151-156` | `api_base_url` 默认 `http://127.0.0.1:8000`；只校验前缀；实际不连接 | 是（env/文件，但无效果） | 删除；Remote 改 `settings.connection.remote.*` 并使用严格解析 | P0 |
| `client/src/config.rs:10-16`；`client/src/http.rs:84-89` | 桌面覆盖请求超时 30 秒；客户端连接超时 10 秒、响应上限 8 MiB、SSE 重连 500ms 由默认值决定；禁重定向、禁系统代理；无自定义 TLS/客户端证书 | 请求超时是；其他否 | `connection.connect_timeout_secs`（若需）；SSE 重连/响应上限首期保留协议常量；Remote 另加 TLS/代理键；始终保持禁重定向 | P1 |
| `platform/src/url_policy.rs:28-42,121-139`；全仓搜索无生产调用者 | URL 策略可禁回环，只包含一个 `allow_loopback` 布尔；云元数据/链路本地/未指定/组播等阻断表固定 | 否（目前未接入） | 安全策略基座；Remote 接入，但不能把元数据阻断表做成用户配置；非回环/不安全连接必须另有显式路径 | 保留安全常量 + 新接入 |
| `platform/src/url_policy.rs:12-25,179-195` | 编译期阻断六个元数据主机、阿里云/腾讯云/AWS IPv6 等地址，并拒绝 userinfo、空白/控制字符、反斜线、端口 0 | 否 | 安全不变量，保留；DNS/重定向等进一步防护另行设计 | 保留 |
| `client/Cargo.toml:18-20`；`engine/Cargo.toml:10-13` | 使用 `rustls-tls-native-roots`；没有自定义根证书/固定证书/客户端身份配置 | 否 | Remote/自签名需要 `connection.remote.tls.*`；默认信任系统根，不能关闭主机名校验 | P0（启用 Remote 前） |
| `ui_runtime.rs:7-40` | 专用 2-worker runtime 承载整个 GPUI 事件循环；没有用户节拍设置 | 否 | 技术运行时，不是轮询配置；保持 | 保留 |
| 当前桌面/平台无 updater 代码、无下载/更新 URL | — | — | `settings.update.*`；仓库地址/签名公钥/下载信任根为受保护构建配置，不给普通用户自由填任意源 | 新功能闸门 |

### 3.5 桌面间接继承的网关默认值

这些值不在桌面源码中写死，但由 `gateway::Config::default()` 实际生效；桌面不能用环境覆盖。它们说明“只设置了一个 bind_addr”并不等于网关安全/资源策略已经明确。

| 网关位置 | 实际默认 | 桌面当前是否可调 | 建议 |
|---|---|---|---|
| `gateway/src/config.rs:29,33` | 请求体上限 64 KiB | 否 | 安全/资源常量；如产品需要可由管理员设置 `gateway.max_body_bytes`，但要有上界 |
| `gateway/src/config.rs:38-41` | 网关请求超时 15 秒（另有回合超时 300 秒） | 否 | 与桌面客户端 30 秒、Agent 10/60/120 秒分开建模；见冲突 C-05 |
| `gateway/src/config.rs:47-50` | 回合超时 300 秒 | 否 | Agent 回合预算属于运行设置；必须与每请求/SSE 语义一致 |
| `gateway/src/config.rs:53-57` | SSE 心跳 15 秒 | 否 | 可保留内部默认；仅当远程/企业网关需要时做成 `gateway.sse_heartbeat_secs`，不是桌面普通设置 |
| `gateway/src/config.rs:427` | 本地免口令 bootstrap 默认开；依赖 loopback 来源判定 | 否 | 只允许在本机回环本地模式；任何对外监听路径必须代码强制关闭，不做普通用户开关 |
| `gateway/src/config.rs:429-436` | 登录限流 10 次/15 分钟、10000 个键 | 否 | 服务端安全策略，保留内部默认；不是环境/桌面配置入口 |
| `gateway/src/config.rs:524-544` | CORS 空、路由路径默认、绑定默认值等 | 否（桌面覆盖 bind） | 路径/健康协议保留常量；CORS 在将来对外服务时单独安全评审 |

### 3.6 单实例之外的平台文件与秘密常量

| 文件:行 | 当前值/行为 | 当前可调 | 分类 |
|---|---|---|---|
| `platform/src/paths.rs:244-252` | 临时名 `.<name>.tmp-<pid>-<纳秒>` | 否 | 文件协议常量 |
| `platform/src/paths.rs:219-242` | 损坏文件旁路名 `<name>.corrupt-<秒>[-n]`，重名递增 | 否 | 文件协议常量 |
| `platform/src/secret.rs:20,23,30,224-227` | 信封版本 1；key 最大 128 字节；仅 ASCII 字母数字与 `._-`；路径 `<root>/secrets/<key>.secret.json` | 否 | 格式/校验常量；不建议做成用户配置 |
| `platform/src/secret.rs:116-178,324-434` | 默认用户范围 DPAPI、无额外 entropy、`CRYPTPROTECT_UI_FORBIDDEN`；`with_machine_scope` 是构造器能力 | 桌面未接入，非配置 | 安全不变量；产品配置不得提供“关闭 DPAPI”或默认放开机器范围 |
| `platform/src/secret.rs:180-213` | `PlaintextSecretStore` 仅开发/跨平台测试 | 只应在测试/开发装配 | 生产禁止选用 |

## 四、刚新增的单实例恢复逻辑专项

### 4.1 现状与证据

工作树中的变更（相对 `HEAD`）新增了 `acquire_in_recovering_stale` 及 `LockAcquisition`，桌面改为调用该入口（`main.rs:231-236`），并新增了恢复已死 PID 锁的测试（`main.rs:329-375`）。相关实现位于 `platform/src/single_instance.rs:245-371,422-596,608-749`。

- 首次获取：`OpenOptions::create_new` 原子创建 `<locks>/<name>.lock`；成功后打开/创建持久 `<name>.guard` 并取得 OS advisory 独占锁，再写 JSON payload `{pid, created_unix_secs, name}`。
- 发现锁已存在：读取快照；校验 payload 的 PID 非零且名称匹配；Windows 用进程查询/等待与进程创建时间判断死进程或 PID 复用，Linux 用 `/proc/<pid>/stat`；其他 Unix 返回未知。未知、活 PID、读/锁失败均保留。
- 只有在取得旁路 advisory 锁、重读并逐字节确认内容和路径未变之后，才删除陈旧 `.lock` 并重试一次 `create_new`；回收前若锁是损坏锁，还要求文件 mtime 已超过宽限期。
- **正常 `Drop` 只删除 `.lock`，不删除 `.guard`**（`single_instance.rs:199-217,422-480`）。注释明确说明旁路文件“永不删除”，用于让旧/新版本与所有回收者持有同一个互斥 inode。

### 4.2 哪些可配置

**没有一项需要成为用户/后台配置。** 建议全部保持编译期常量：

| 常量/行为 | 值 | 理由 |
|---|---|---|
| 实例名 | `chiron-desktop`（`main.rs:23`） | 产品身份与锁协议名称；可配会让同一用户的不同进程各用一把锁，破坏单实例 |
| 锁目录 | `locks`（`single_instance.rs:26`） | 固定的数据目录子布局；由数据根派生，不是独立设置 |
| 文件格式 | `<name>.lock`、`<name>.guard`；JSON payload（`379-381,553-555`） | 新旧版本互操作协议。改名需要版本化迁移；`.guard` 的持久 inode 语义尤其不能由用户关闭 |
| 损坏锁宽限 | 2 秒（`CORRUPT_LOCK_GRACE`，34 行） | 兼容尚未取得 advisory 锁的旧版本在“创建锁文件—写 payload”窗口中的安全余量；调小会制造误回收风险 |
| PID 复用判断容差 | 2 秒（`PROCESS_IDENTITY_GRACE_SECS`，40 行） | 秒级时间戳的保守容差；调小可能把刚复用的 PID 错当原持有者死亡；仅延迟回收，不冒进 |
| 名称上限 | 64 字节，允许 ASCII 字母数字与 `._-`，不能以 `.` 开头（`29,722-742`） | 路径安全/格式校验 |
| Windows FILETIME 换算 | `116_444_736_000_000_000`（41-43 行） | 平台时间格式常量 |
| 回环外的单实例范围 | 锁位于每个数据目录内（`main.rs:231-236`） | 当前设计事实，不是可调项。若产品要求“每个 Windows 用户只允许一个 Chiron 进程”，当数据目录可通过路径参数改变时该保证不成立；这是产品策略问题，应改代码，不应加环境开关 |

### 4.3 `.guard` 的运维影响

1. 首次成功启动后，`<data_root>/locks/chiron-desktop.guard` 就会存在。正常退出后 `.lock` 消失、`.guard` 仍保留；异常退出则两者都可能存在；下一次恢复陈旧 `.lock` 后 `.guard` 仍然保留。它是空旁路文件，**不是待清理的临时文件**。
2. 支持脚本/清理工具不得在程序运行中删除 `locks/` 中的 `.lock` 或 `.guard`。删除正在使用的 `.guard` 会让回收者创建另一个 inode，不再与当前持有者互斥，可能绕过恢复保护；删除 `.lock` 也会制造“文件锁已丢但 guard 仍被持有”的分裂状态。清理整个 `locks/` 必须在确认桌面和未来 updater 均已退出后执行。
3. 备份/恢复整个数据目录可带上 `.guard`；它本身不含数据，OS 锁句柄不会跨进程复制。恢复后只需确认没有并行进程即可。
4. 旧版本不认识 `.guard`，仍只看 `.lock`；新增的 2 秒宽限就是为了兼容这个窗口。升级/回滚过程中不要把 `.guard` 当残留删掉。
5. 新增恢复测试覆盖了活进程拒绝、快照变化、重试抢锁失败、损坏锁新鲜/被持有时保留等路径；没有测试明确断言 `.guard` 永久保留或运行中误删的后果。运维说明是必要的，不能靠“回收成功即全都干净”。

### 4.4 时序风险

当前 `Config::load()` 会在获取单实例锁之前把一个损坏的 `config.json` 改名备份（`main.rs:29-35` 早于 `62-110`）。第二个并发启动的进程也能执行这次写盘；如果将来配置改成后台可写，这个先后顺序更会变成并发修改风险。建议把“读取用于启动的最小信息”和“任何非只读的配置初始化/修复”分开，把锁的获取放在会产生写入的初始化之前，或让读取/修复也在锁内执行。现有日志中“另一个实例已退出”的分支还会再次读取 holder 信息（`main.rs:238-255`），这是诊断行为，不是配置项。

### 4.5 单实例与其他配置的耦合

- `CHIRON_CONFIG_PATH` 可以指向另一个数据目录；每个目录有同名但不同路径的锁，因此可以同时运行多个“chiron-desktop”进程，各自使用独立 SQLite。这可能是多剖面的有意能力，但如果生产目标是“全局单实例”，当前锁并不提供。
- 单实例恢复是“进程级”锁；没有跨进程的配置修订号、没有 DB 配置 CAS，也没有 updater 参与的锁。未来 updater 应使用新的 `chiron-updater` 等固定实例名并在同一产品策略下协调，不能通过配置让 updater 绕开锁（当前仅有测试名，不是实现）。

## 五、重复、冲突与接入缺口

### C-01 `API_BASE_URL` 的语义与现实相反（P0）

`config.rs:37,134-149` 把 `api_base_url` 当远程 API 地址保存，默认是 `127.0.0.1:8000`；但 `main.rs:202-228` 传入的是 `ServiceInfo`，后者来自每次启动绑定到 `127.0.0.1:0` 的内嵌网关。结果：

- 设置该值的用户会以为连到了远程或固定本地服务，实际上没有效果；
- 默认端口 8000 与实际临时端口不兼容，形成误导性默认；
- 只做 `starts_with`，连 `http://` 这种无 host 的值也可能通过该层校验，且未禁止 userinfo/回环外/云元数据，绝不能直接拿它启用 Remote；
- 这与 `CHIRON_OPENAI_BASE_URL` 名称相近但完全不同层，用户很容易混淆“网关地址”“远程服务地址”“模型 Provider 地址”。

处理：要么在桌面生产配置中移除它，要么定义独立的 `connection.mode` / `connection.remote.base_url`，并由严格 URL 校验和 Remote 生命周期真正消费。删除死字段比保留一个“看似可配”的字段安全。

### C-02 Agent 环境配置与 Provider 注册表形成两条权威路径（P0）

`runtime.rs:361-409` 把环境 Agent 注入网关；`gateway/src/provider_registry.rs:1-4,55-127` 又允许 DB 中启用的默认 Provider 覆盖它，否则回退旧环境 Provider。模型 Provider 记录目前只有 `api_key_env` 引用、没有 DPAPI 消费点；`DpapiSecretStore` 在全仓没有生产调用者。于是：

- 环境变量一套（需要重启且 Windows GUI 用户难以管理）；
- DB 一套（可在 UI 配置 base URL/model，但凭据仍要进程环境，修改环境仍需重启）；
- 两者都可影响回合执行，用户难以判断哪套生效。

生产目标要求消除回退分支和凭据环境引用，而不是新增更多 `CHIRON_*` 名称。已有 Provider 注册表和 `user_preferences` 都不能单独充当统一桌面配置层：前者是部署级模型注册表，后者 `deny_unknown_fields` 只接受 theme/language（`store/src/model.rs:85-96`）。

### C-03 缺少统一动态配置层（P0）

`Config` 只有两个字段且生产只读；`Config::save_to` 仅测试使用；启动没有后台设置 API。网关、工作区、Agent、Market/Media 在四个不同阶段读取环境；网关的资源/安全默认值靠 `Config::default()` 隐式带入，桌面无法显式设置。现有 SQLite `settings` 表（`store/src/model.rs:1031-1040`、`store/src/store.rs:2063-2115`）是任意 JSON，缺少桌面类型的校验、修订/通知和启动接线；除 store 自身测试/迁移外没有生产消费方。要满足 Remote/Updater/CUA 的配置需求，必须先有单一配置服务，否则每项功能都会自然新增环境变量。

### C-04 数据目录存在两套相互矛盾的契约（P1）

| 维度 | desktop `config.rs` | platform `paths.rs` |
|---|---|---|
| 入口 | `CHIRON_CONFIG_PATH` → `CHIRON_DATA_DIR` → `APPDATA` → `HOME` → `temp_dir` | `CHIRON_DATA_DIR` → 平台默认 |
| `CHIRON_CONFIG_PATH` | 最高优先级，父目录即数据目录 | 不认识该变量 |
| Windows 缺 `APPDATA` | 继续回退 `HOME`/临时目录 | 直接 `DataDirUnavailable` |
| 非 Windows 回退 | `HOME/Chiron`/临时目录；大小写固定 `Chiron` | `XDG_DATA_HOME/chiron` → `HOME/.local/share/chiron` |
| 当前生产调用 | `Config::data_dir_for` 驱动 SQLite/锁 | `paths::data_dir()`/`ensure_data_dir()`/`single_instance::acquire()` 无生产调用者，仅平台自身测试/潜在调用者 |

`CHIRON_DATA_DIR` 的常量名还分别在 `desktop/src/config.rs:16` 与 `platform/src/paths.rs:18` 重复定义。当前桌面路径暂不调用平台无参 `acquire()`，所以这是潜在冲突；一旦新增设置存储、清理工具或插件调用平台 helper，两者可能选出不同的数据根。必须只保留一个根解析器。

### C-05 超时与重试被拆成多套，无语义总表（P1）

`CHIRON_REQUEST_TIMEOUT_SECS=30` 只改桌面客户端每请求超时，范围 1–600；内嵌网关默认请求超时 15 秒、回合 300 秒；Agent Provider 默认连接 10/响应头 60/流空闲 120 秒且只有三个独立环境变量；客户端连接超时 10 秒、SSE 重连 500ms 不由桌面配置。它们语义分别是“一次有限 HTTP 请求”“网关请求”“回合”“TCP/TLS 连接”“响应头/流空闲”，不能互相替代，也没有一个地方展示最终有效值。特别是 SSE 只用手动超时约束握手、之后允许长连接（`client/src/native_sse.rs:77-107`），若 Remote 直接复用 30 秒客户端超时，需要按该实现核对，不能把它误当“长连接总时长”。

### C-06 启动失败静默降级且永不恢复（P0 可用性 / P1 实现）

`connect_embedded_gateway` 无论等待超时、状态失败还是客户端构造失败都返回 `None`，注释明确“以无 client 的静态壳继续启动”（`main.rs:184-221,163-169`）。等待只有 10 秒且每个等待者独立计时，超时之后日志线程可能看到服务 Ready，但主线程已经永久拿不到 client；慢 SQLite 迁移/首次初始化会触发。产品应把“服务就绪超时/错误”作为有类型的启动策略并在 UI 可恢复地重试，而不是把超时藏成常量。是否要求后端必达、是否允许仅壳启动、是否后台重连，属于未来 `startup.*` 设置。

### C-07 URL 校验有三套，强度/是否被调用不一致（P1）

- 桌面 `Config::validate`：仅 scheme 前缀，不解析 host、userinfo、端口、查询、路径。
- `chiron-client::ClientConfig`：用 `url::Url` 严格拒绝 userinfo/query/fragment，保留路径；`HttpChironClient` 禁重定向/系统代理。
- `platform::url_policy`：专门防 SSRF，但全仓无生产调用者，只有测试。它允许任意非回环公网/私网主机；仅靠 `allow_loopback` 无法表达“只允许 HTTPS、只允许特定网络范围、必须显式同意非回环”这一 Remote 策略。

Remote 不得新增第四套校验，必须选一个共享安全策略并把桌面/Agent/更新器的出站地址都接上，同时保留“不跟随重定向/绝不携带凭据到其他源”。

### C-08 文件原子写与损坏旁路有两套实现（P2）

桌面 `config.rs` 自带临时名/损坏备份和“仅测试”的 `save_to`，平台 `paths.rs` 另有 `atomic_write`（`.<name>.tmp-<pid>-<纳秒>`）与 `backup_corrupt`（`<name>.corrupt-<秒>[-n]`）；后两者的生产调用只有平台自身或 secret/workspace，配置不使用。两套命名/备份算法会增加运维清理与测试矩阵，建议以平台实现为单一底层，不把文件名变配置。

### C-09 桌面没有文件日志/诊断，默认值又全部内嵌（P1）

`init_tracing` 固定 INFO，无 appender、目录、轮转、保留、脱敏策略配置；GUI 从快捷方式启动通常看不到控制台，因此服务超时、锁恢复、Provider 降级等关键诊断容易丢失。全仓审计范围内未发现 panic hook、crash dump、WER/Minidump 集成。需要可配置的日志级别/文件开关/轮转，而日志目录、脱敏规则、不得记录密钥等安全不变量应固定。

### C-10 面向 Remote 的安全/信任配置缺失，现有本地约束不能直接复用（P0 启用前）

当前只有本地回环：网关强制绑定回环并二次检查；`local_bootstrap=true` 靠 loopback 来源保护；客户端禁用代理/重定向并只信任系统原生根。若将来改为连远程或对外暴露：

- 没有 `connection.mode`、远端 URL/鉴权/证书/代理模型；
- 自签名服务器需要显式根证书/指纹进信任配置，不能只是 `http` 或关闭 TLS 校验；
- `local_bootstrap` 必须由部署模式强制关闭，不能通过普通用户设置打开；
- 更新器若引入，必须固定或签名保护仓库/公钥/下载源，不能把“任意更新 URL”做成环境/普通配置。当前 Rust 桌面/平台没有 updater 实现，所有更新 URL 属于新增设计，而非需要迁移的现有硬编码值。

### C-11 主题/欢迎语无需部署配置化，这是合理的

窗口标题来自产品名；版本来自 workspace；欢迎语随登录用户姓名动态生成（`ui/src/pages/home.rs:1903-1907`）；首屏初始主题/语言固定，认证后由既有用户偏好覆盖，默认值也在 store 中（Chiron Dark + zh-CN）。不应为了“配置化”把品牌、版本、欢迎文案变成可由远程或环境注入的字段；若要多语言欢迎文案，应走产品文案/本地化资源，而非部署配置。

## 六、统一配置层与未来生产配置需求

### 6.1 当前缺失的接入点

| 接入点 | 现状 | 下一代职责 |
|---|---|---|
| 启动根/路径 | 桌面 `Config` 与平台 `paths` 两套 | 一个 `bootstrap/profile` 解析器；固定 Known Folder、数据根、单实例名；只允许显式、非业务性的剖面选择 |
| 配置模型 | `desktop/src/config.rs:34-48` 两个字段，无 schema | 有类型的 `DesktopSettings`，带 schema 版本、校验、默认、修订号；未知/非法字段明确报错，不静默忽略 |
| 持久化 | `Config::load` 只读文件；`save_to` 生产未用；`settings` 表未接线 | 在取得数据目录/单实例保护后打开 SQLite，经类型化 repository 读写设备级设置；不复用用户主题偏好的 `user_preferences` |
| 密钥 | DPAPI 已在 `platform/src/secret.rs`，但桌面/网关无生产调用 | 配置只保存 `secret_ref`；凭据由 DPAPI 解析，调试与日志脱敏，设置 UI 不显示明文 |
| 网关装配 | `Config::default()` + 两个 env 钩子 | 显式传入从设置推导的 gateway 配置；桌面不再调用 env hooks |
| Agent 装配 | 启动前 `agent::load()` 冻结环境配置 | 在 DB/设置可用后解析 Provider/凭据；设置变更按需更新或标注重启 |
| 变更传播 | 无 | 设置服务提交后发出版本/事件；可热更新字段原子替换、需要重启字段打标，不在模块中各自读环境 |

推荐的归属：

- `chiron-platform` **只保留 OS 能力**：路径解析/守卫、原子文件写、DPAPI、单实例、URL/SSRF 策略；不要把“Remote 模式”“更新频道”“CUA 授权”等产品语义塞进平台通用层。
- 桌面层拥有 `DesktopSettings`、默认/校验、变更通知和装配。跨进程/网关需要的配置以类型化参数显式传递；SQLite 存储由 store 提供专门的方法，避免暴露任意键值写口给前端。
- 若网关/CLI 也需要只读共享的部分，再抽共享配置类型；不要复制规则或用环境变量互传。

### 6.2 分层与优先级

建议的唯一优先级：

```text
编译期/产品不变量（安全、协议、格式；不可被覆盖）
  < 编译期产品默认值
  < 可选的启动 bootstrap 文件（只放打开 DB/选择剖面所必需、且不含秘密的字段）
  < SQLite DesktopSettings（正常运行的设备级权威配置；schema + revision）
秘密不参与普通覆盖：由设置中的 secret_ref 指向 DPAPI 条目
测试/开发通过依赖注入覆盖，不读生产进程环境
```

启动顺序建议：解析固定数据根 → 取得数据目录锁 → 打开 SQLite → 读取 `DesktopSettings`（失败则进入恢复界面，不静默当默认）→ 按模式启动本地网关或 Remote 客户端/更新检查/CUA → 显示可恢复错误。当前 store 是在服务线程里打开，主线程拿不到设置，必须把这个装配点前移或抽出只读的 store/settings 句柄；不要为了在 DB 打开前读模式而重新引入环境变量。

bootstrap 文件如暂不必要可以不提供；若需要，只允许固定位置的一个文件，且绝不能与 DB 中某个键重复定义。正常生产路径不要求存在 `config.json`。若保留多剖面，用显式启动参数选择目录，不进入普通设置。

### 6.3 建议新增配置（仅为设计清单）

#### A. 连接、网络、证书与启动

| 建议键 | 默认/取值 | 说明与优先级 |
|---|---|---|
| `connection.mode` | `local`（默认）/ `cloud`（或 `remote`） | 需要重启或可重建运行时的设备级设置；决定启动内嵌网关还是远程客户端。Remote 未实现前保持 `local`，不能让配置悄悄切走 |
| `connection.remote.base_url` | 无默认；cloud 模式必填 | 用共享严格 URL 策略，要求可证明的目标/HTTPS；不复用废弃的 `api_base_url` |
| `connection.remote.allowed_origins` 或 `allowed_hosts` | 空/仅用户确认过的目标 | 防止切换目标后把本地会话令牌发到未确认源；不要把回环作为远程默认 |
| `connection.remote.allow_non_loopback` | `false` | 真正的 Remote 非回环/局域网目标需要显式许可并提示；该开关不能绕过云元数据/链路本地等阻断，也不能把 bearer 发往明文远端 |
| `connection.remote.allow_insecure_http` | 不建议提供；若确有需求，仅发布构建之外的开发构建/仅回环可用 | 不把它作为普通“允许不安全连接”开关。生产自签名应通过信任根解决，不是关掉 HTTPS 或证书校验 |
| `connection.remote.tls.trust` | `system`（默认）/ `custom_roots` | 默认使用系统根；自签名/私签 CA 走显式信任配置。不要提供关闭主机名/证书有效性校验的开关 |
| `connection.remote.tls.custom_roots` | `[]`；文件引用列表 | 管理员放置的 PEM/DER，启动/更新时校验可读、格式与权限；只引用文件，不在 JSON 内嵌私钥 |
| `connection.remote.tls.pinned_sha256` | 无/可选 | 适合已知服务器的自签名证书/公钥固定；与主机名校验并用；轮换需要产品流程 |
| `connection.remote.auth.secret_ref` | 无；cloud 模式必填 | 会话/刷新/机器令牌存 DPAPI；设置中只保存引用，按端点/账号隔离，不写日志 |
| `connection.remote.proxy_mode`（及可选 `proxy_url`） | `none`/系统默认视产品；本地回环始终直连 | 当前客户端是 `.no_proxy()`；Remote 企业网络若需代理，应显式配置并验证不把本地回环流量送代理，认证信息走 secret_ref |
| `connection.connect_timeout_secs` | 10 | 仅当产品需要独立调 TCP/TLS 建连；首期可与请求超时合并以减少配置面 |
| `connection.request_timeout_secs` | 30；保留 1–600 或产品复核后的边界 | 迁移当前 `CHIRON_REQUEST_TIMEOUT_SECS`；同步定义它是有限请求/SSE 握手，不是长连接或回合总时长 |
| `connection.remote.retry_policy` | 有限次数+上限退避，或沿用内部 SSE 重连 | 先只暴露“是否自动重试/最大次数”等少量设置；不把 500ms 初始退避、倍率、抖动全部做成用户项。SSE 重连保留兜底上限 |
| `startup.require_backend` | 生产建议 `true` | 后端不可用时进入可重试错误态，而不是永久静态壳；允许“仅壳/离线”必须以明确设置表达 |
| `startup.service_ready_timeout_secs` | 10 | 迁移固定 10 秒；慢盘可调，但保留下限/上限；与单实例恢复宽限无关 |
| `startup.remote_connect_timeout_secs` | 无/按 Remote | 启动时远程连通性检查的预算；可以异步，不阻塞窗口创建 |
| `startup.retry_policy` | 有界退避、可取消 | 统一启动/恢复行为；错误必须可恢复、可观测，不能只写日志 |
| `startup.update_check_policy` | `background`（推荐）/`blocking`/`off` | 更新检查不应阻塞首屏；与 updater 的启动检查策略对应 |

#### B. 更新（当前无实现，启用前需要）

| 建议键 | 默认/取值 | 说明 |
|---|---|---|
| `update.channel` | `stable`（默认）/`beta`（仅产品确认的频道） | 选择已签名 manifest 中符合频道且不降级的版本；频道不能改变信任根 |
| `update.check_on_startup` | `true`（推荐后台） | 与 `startup.update_check_policy` 二选一，避免重复语义 |
| `update.check_interval_minutes` | 产品默认（如 360），有下限 | 定时检查是可选功能；无网络/离线不应阻塞或反复弹窗 |
| `update.auto_download` | `false`（推荐显式同意） | 下载可计量流量；下载后仍需签名验证 |
| `update.install_policy` | `on_quit`（推荐）/`manual` | 自动安装重启需单独用户审批；不能静默替换运行中二进制 |
| 构建期配置，**不做普通设置** | 仓库/更新源允许列表、发布者、签名公钥/密钥 ID | 若必须支持企业镜像，应由管理员部署的受保护源配置承担并固定签名公钥；禁止普通用户填任意 `feed_url` 或“跳过签名校验” |

GitHub Releases 的地址应由编译期/受保护构建配置决定。当前代码没有任何 update URL、updater 依赖或更新器单实例，因此上述均为未来项；切勿把测试字符串 `chiron-updater` 误认成已有实现。

#### C. CUA

| 建议键 | 默认/取值 | 说明 |
|---|---|---|
| `cua.enabled` | `false`（默认） | 本地设备级启用开关；远程账号/服务端不能静默开启本机控制能力 |
| `cua.capabilities` 或分组开关 | 空/最小集合 | 屏幕读取、鼠标键盘输入、应用控制等能力分开；首次启用需本地用户确认、显示权限状态 |
| `cua.authorization_mode` | `ask_every_time`（推荐）/`session_allow`/`deny` | 高风险动作默认逐次批准；不得用“全局自动批准”布尔值；远程会话触发本地 CUA 需额外的每会话本地授权 |
| `cua.allow_remote_control` | `false` | 云/远程会话能否驱动本机 CUA 的独立边界；开启应要求本机确认，并显示正在被控制 |
| `cua.approval_ttl_seconds` | 短时（如 300） | 仅对“会话内允许”有意义的临时授权过期时间；不是必须暴露给普通用户 |
| `cua.allowed_apps`（如需要） | 空/显式列表 | 应用级最小权限；目录/程序路径校验在代码中固定，不能由远端写入任意路径 |
| `cua.audit_log_enabled` / 日志保留 | 开启审计；保留量可配 | 审计应记录批准/拒绝/执行摘要与操作者，不记录密钥/敏感屏幕内容；保留策略与普通日志解耦 |

#### D. Agent/Provider、部署与诊断

| 建议键/数据模型 | 默认/说明 |
|---|---|
| `agent.default_provider_id` | 无默认；由现有模型 Provider 注册表选择启用记录。保持部署级/本机级边界，不把它和 per-user 聊天偏好混在一起 |
| `model_providers.<id>.base_url`、`default_model` | 复用现有 Provider 记录字段与 engine 校验；当前已经入库 |
| `model_providers.<id>.credential_ref` | 取代 `api_key_env` 的新凭据来源，指向 DPAPI 条目；无密钥端点用显式“无凭据”，不要用空字符串猜测 |
| `model_providers.<id>.connect_timeout_secs` / `response_timeout_secs` / `idle_timeout_secs` | 迁移三个桌面环境变量；默认 10/60/120，实际优先读注册表记录。若 Provider 记录由 UI 编辑，需在写时校验范围 |
| `workspace.root` | 默认 `<data_root>/workspace`；用户可选绝对路径，保留“不能是文件系统根”等校验。目前由 `CHIRON_WORKSPACE_ROOT` 提供 |
| `deployment.market_index_path`、`deployment.media_root_path` | 默认无；管理员/部署设置，不来自客户端。当前分别由两个 `CHIRON_GATEWAY_*` 提供 |
| `logging.file_enabled`、`logging.level`、`logging.rotation_max_mb`、`logging.retain_files` | 生产建议文件开启、level 默认 INFO；目录固定在数据根下，由支持界面展示。级别/保留可配，密钥脱敏和禁止记录敏感正文不可配 |
| `diagnostics.crash_dumps.enabled`、`diagnostics.crash_dumps.retain` | 默认按产品隐私策略（推荐显式同意/可关闭）；转储可能含内存敏感信息，需本地保存、告知与保留期限 |
| `gateway.request_timeout_secs`、`gateway.turn_timeout_secs`、`gateway.max_body_bytes`、`gateway.sse_heartbeat_secs` | 仅当产品确认需要管理员可调时暴露；否则保留内部默认并在文档说明。本地 `local_bootstrap` 不应成为桌面开关；对外服务模式必须强制关闭 |

不要为 `CHIRON_GATEWAY_HEALTH_PATH`、CORS、路由路径、协议状态词等设计用户设置；它们属于协议/安全常量。若 Remote 是连接别人的服务，**不要**把本地网关的 18 个 `CHIRON_GATEWAY_*` 环境变量整体搬进桌面设置充数。

### 6.4 优先级与动态性

- **可后台动态更新**：更新频道/检查策略、日志级别/保留、CUA 非安全默认的部分偏好、Provider 模型/超时（重建 Provider 后生效）、连接请求超时，经设置服务校验和应用。
- **可配置但需要重启/重建运行时**：`connection.mode`、Remote URL/证书/代理/鉴权、本地服务监听策略（若将来存在）、workspace 根、需要改变网关构造的资源上限。UI 必须显示“重启生效”，不要伪装成热更新。
- **只读派生、不可普通配置**：数据根/配置文件名、数据库名、锁名/锁目录、单例语义、日志位置的安全边界、回环绑定、云元数据阻断、DPAPI 范围、TLS 校验/签名校验不变量。
- **必须本地授权，不得由云端下发**：Remote 目标信任、CUA 本机启用/控制授权、更新源信任/自动安装。来自云端的只应是“建议”或需本地同意的操作，而不是无确认写入本机配置。

## 七、应保留为常量的值

1. **安全不变量**：本地网关只绑定/接受回环；`local_bootstrap` 在任何对外暴露前强制关闭；URL 策略的元数据/链路本地/组播/未指定阻断；userinfo/空格/反斜线/端口 0 拒绝；禁止重定向；内嵌客户端禁系统代理；DPAPI 用户范围与无 UI 提示；TLS 主机名与证书校验；未来更新包签名公钥/流程。这些只能由安全评审和代码版本演进，不能成为用户或环境开关。
2. **文件与互操作协议**：`.lock`/`.guard` 名称与持久 inode、2 秒损坏宽限与 PID 复用容差、JSON 锁格式、DPAPI 信封 v1/密钥约束、`chiron.db`、`config.corrupt-*`/临时名格式、`secrets/<key>.secret.json`、线程/任务名称。名称或宽限做错会直接破坏单实例/解密/回滚兼容。
3. **产品身份与发布元数据**：`Chiron`、窗口标题、workspace 版本、更新频道允许枚举与签名信任根、数据目录产品名（改名需要迁移与双目录策略）。不是运行时“偏好”。
4. **资源与本地生命周期参数**：UI/服务 worker 数、线程名、5 秒本地健康探测、3 秒优雅关闭、SSE 初始重连/退避常数、客户端 8 MiB 响应上限等，首期不暴露。资源参数如确需优化，应按硬件/基准自动推导或作为内部发布参数，不应制造用户配置面。注意“启动策略/超时是否阻塞用户”是产品行为，与这些内部常量不同：前者应由 `startup.*` 显式表达。
5. **校验边界**：请求超时的最小/最大值、Agent 超时正数/上限、路径绝对性与禁止文件系统根、Provider URL/model 校验。只有默认值和少数运行时值进入设置，边界留在 Rust 类型/验证代码中。
6. **异常文案、健康状态、协议路由和 `/healthz` 等**：属于协议/本地化资源，不建立后台动态配置项。欢迎语和品牌文案也不进入部署配置。

测试用 `mode_from_lookup`/`load_from_lookup` 的查表闭包是正确边界：测试不应要求污染进程环境；生产也不应因测试便利而新增环境入口。

## 八、迁移批次

| 批次 | 内容 | 删除/替代的环境变量 | 退出条件 |
|---|---|---|---|
| 0：去误导（立即） | 从桌面生产配置模型移除未消费的 `api_base_url` 和 `CHIRON_API_BASE_URL`，或在文档与代码中明确它不再代表实际网关；删除/合并无生产调用的 `save_to`/路径重复实现前先确认测试只需；给 `.guard` 增加运维说明 | 从 10 个直接变量中减少 `CHIRON_API_BASE_URL` | 用户不再能设置一个“看似远程”但无效的字段；Remote 设计不继承该名称 |
| 1：配置基座 | 统一数据根与固定 Known Folder；一个有类型的启动/装配点；取得单实例保护后访问设备设置；接入 SQLite 类型化存储、schema/revision/变更通知；把 DPAPI 用于密钥引用；先锁后做会写入的初始化 | 移除 `CHIRON_CONFIG_PATH`/`CHIRON_DATA_DIR` 的正常生产用途（可选启动参数替代多剖面） | 设置读写有单一权威与校验；测试只用注入；无功能直接读环境 |
| 2：本地零环境 | 迁移请求超时、启动检查策略、Agent/Provider（base URL/model/三超时+secure ref）、workspace/Market/Media；接入日志级别/文件/轮转；本地运行时显式接收网关配置 | 剩余全部 8 个直接变量与 3 个间接变量；之后桌面不触发 Provider 的 `api_key_env` 路径 | 正常生产无需设置任何 `CHIRON_*`；错误/权限反转有可恢复 UI；本地安全常量仍不可调 |
| 3：Remote/Cloud | 引入模式、远端 URL、网络范围/非回环确认、TLS 系统/自定义根/固定、认证 secret_ref、代理、连接超时与启动连通策略；接入统一的 URL 策略和重定向/凭据规则 | 不会重新引入 `CHIRON_API_BASE_URL` 等新环境变量 | 远程功能默认关闭；无隐式回退到本地临时网关做“远程”；无禁用证书校验的普通开关；安全用例覆盖 |
| 4：Updater | 在启动/后台任务层接更新频道/策略；固定仓库/签名信任根；更新器与桌面锁协调；下载/安装/回滚审计 | 不新增环境变量 | 更新包签名/版本回退防护验证；无任意 feed URL 用户入口；后台检查不阻塞首屏 |
| 5：CUA | 本机启用、能力分组、逐次/会话授权、远端控制独立闸门、审计与保留 | 不新增环境变量 | 默认关闭；权限降级与远程登录均不能静默开启；本地用户可见且可撤销 |

迁移应是单权威切换：同一字段不要长期同时“写 DB 又让环境覆盖”。由于生产目标明确无需旧库迁移，应尽早移除桌面旧环境 Provider 回退，而不是为旧配置维护无限期兼容层；CLI 自己的环境入口另由 CLI 审计负责，不把其存在当成桌面保留环境变量的理由。

## 九、Top 10（P0/P1 各五项）

| 级别 | 排名 | 发现 | 必须采取的动作 |
|---|---|---|---|
| P0 | 1 | `api_base_url`/`CHIRON_API_BASE_URL` 被加载但被忽略，默认端口 8000 与实际临时端口不符，校验仅 scheme 前缀 | 删除或重新设计；Remote 用独立模式与严格 URL，禁止静默失效 |
| P0 | 2 | Agent 凭据仅环境变量；模型 Provider 注册表也仅环境变量引用；DPAPI 无生产接入；存在 DB 与环境双 Provider 权威 | Provider 配置进 DB、凭据进 DPAPI 并仅保存引用；移除桌面旧环境回退 |
| P0 | 3 | 无有类型、可写、可通知的桌面动态配置层；SQLite `settings` 未接线；启动路径各自读环境 | 建立 `DesktopSettings` repository、schema/revision 与设置服务；更新所有装配点 |
| P0 | 4 | 10 秒服务就绪等待硬编码；主线程超时/失败后永久无 client 静态壳，日志线程即使后来 Ready 也不恢复；关闭还有无限 `join` | 引入启动策略与可恢复状态，不阻塞首屏；给退出总期限并记录残留（关闭问题也属同批次生命周期修复） |
| P0 | 5 | Remote 所需安全模型不存在：URL 策略未接入、无自定义 TLS/客户端认证/代理、`local_bootstrap` 仍为本地默认真、无更新签名/源策略 | 在启用 Remote/非回环/自签名或 updater 前完成统一网络与信任策略；不要复用本地默认 |
| P1 | 1 | 单实例是“每数据目录一个”，不是全局唯一；`.guard` 永久保留且运维误删会造成锁分裂 | 明确产品语义；把 `.guard` 当运行态协议文件写入支持/备份/清理说明；不要提供配置开关绕过 |
| P1 | 2 | 无文件日志/轮转/崩溃转储；关键启动失败对 GUI 用户不可见 | 在固定数据根下补日志与崩溃诊断设置；保留 INFO/脱敏等安全约束 |
| P1 | 3 | `CHIRON_DATA_DIR`/`CHIRON_CONFIG_PATH`/平台路径两套根语义，Windows 缺失回退行为不同；同名常量重复 | 单一解析器和固定布局；平台 helper 与桌面对齐 |
| P1 | 4 | 请求 30 秒、网关 15/300 秒、Agent 10/60/120 秒、客户端连接/重连各自默认且分散，无有效值展示；重试策略未统一 | 建超时语义表；只暴露必要默认/值，边界保留常量；为 Remote 明确 SSE 握手与重连，不新增环境变量 |
| P1 | 5 | 数据根两套之外，配置备份/原子写也两套；配置加载与损坏备份发生在单实例锁之前，未来可写配置会并发修改 | 单一平台原子/备份实现；锁保护所有配置写入初始化；`.guard` 与其他运行态文件不与用户配置混淆 |

> 以上 P0 不表示当前本地回环版本已经可利用；第 1、5 项是启用 Remote/非回环功能的硬闸门，第 2 项是生产零环境目标与凭据安全的硬闸门，第 4 项是生产可用性硬闸门。单实例恢复逻辑本身的安全常量设计合理，剩余工作主要是运维说明、语义选择与生命周期顺序，不应通过新增环境变量“修正”。
