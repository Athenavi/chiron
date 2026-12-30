# Chiron 硬编码配置与环境变量审计汇总

- 日期：2026-12-30
- 范围：`rust/crates/**` 的 Rust 生产代码（10 个 crate）。旧 Electron/Vue/Go/Python 栈不纳入本批；
  其中仍承担生产职责的配置语义应在退役前按 PRD §11 迁入统一配置层。
- 方法：6 条只读审计线并行扫描；逐行清单、文件:行证据、重复冲突和保留常量表见各分报告。
  分报告记录各自的 HEAD/工作树快照（主要基于 `1068f37` 及当时代码），本汇总由 root 在基线
  `5d8c655` 上交叉核对。
- 用户目标：**最小化环境变量需求**；运行时可调项应变成**后台动态配置选项或配置文件引用**；
  安全不变量、协议/契约常量、schema/加密参数与 DSH 设计 token 保留编译期。

## 1. 分报告索引

| 范围 | 报告 | 环境变量计数 | 硬编码/配置项与关键计数 |
| --- | --- | --- | --- |
| 网关 + CLI | [gateway-cli.md](gateway-cli.md) | 25 个自有 env（22 网关 + 3 OpenAI） | CLI 实际只消费 5 个；20 个网关 env 静默无效；11 可消除、11 转配置、3 由 Provider/秘密存储替代 |
| 桌面 + 平台 | [desktop-platform.md](desktop-platform.md) | 13 个生效的 `CHIRON_*`（10 直接 + 3 间接） | 目标正常桌面 **0–1 个自定义 env**；`api_base_url` 加载但未生效；DPAPI 尚无生产调用点；P0 5 项 |
| 引擎 + 存储 + 契约 | [engine-store.md](engine-store.md) | 1 个运行时 env（`CHIRON_WORKSPACE_ROOT`） | 54 行硬编码/配置表；10 个缺口；10 组重复/冲突；**1 处运行时 env**、另有编译期 `CARGO_PKG_VERSION` |
| UI 核心 + Web | [ui-core.md](ui-core.md) | 0 个运行时 env；0 个 `env!`/`option_env!` | 27 项表内 + 2 项表外 P0；11 组重复冲突；**258 个设计/几何常量应保留**；127 个 i18n key |
| UI 页面 | [ui-pages.md](ui-pages.md) | 0 个运行时 env | 19 条行动项：P0 0 / P1 8 / P2 11；16 页面 + page_host 覆盖；无轮询/外部更新 URL/默认模型硬编码 |
| 客户端 | [client.md](client.md) | 0 个运行时 env；1 个编译期 env（UA 版本） | 43 项：P0 1 / P1 11 / P2 31；ClientConfig 5 字段；无自定义 header、无 token 持久化 |

关联生产设计：[远程连接 + 设备桥 + cua-driver 授权](../production-remote-cua-design.md)、
[Windows 发布、自签名与增量更新](../production-release-update-design.md)。

## 2. 最高优先级问题（P0）

1. **配置静默失效（gateway/CLI）**：`chiron-cli serve` 用 `Config { ..Default::default() }`
   并只手工接入 Market/Media helper，`Config::from_env()` 没有生产调用者。结果：CORS、本地
   bootstrap 开关（`CHIRON_GATEWAY_LOCAL_BOOTSTRAP=false`）、登录限流、请求/回合超时、请求体上限、
   SSE 心跳等 20 个 env 设置后不生效；桌面内嵌网关同样如此。
2. **Provider 两套来源与“无 env 即无 Agent”**：CLI 只有同时提供 `CHIRON_OPENAI_API_KEY` 与
   `CHIRON_OPENAI_MODEL` 才注入 `AgentService`；即使数据库 v14 Provider 配置了默认项，没有 env
   时 Agent 回合仍 503。`GET /v1/models` 展示的是环境 Provider，而回合实际优先数据库默认项，
   配置来源与可见性不一致。
3. **密钥仅能来自进程环境**：Provider 记录的 `apiKeyEnv` 只是环境变量名；没有 DPAPI/KMS
   `credential_ref`，也没有生产调用点。普通桌面用户无法安全录入/轮换 API key。
4. **动态配置底座不足**：`settings` 表允许任意 JSON，只有 `json_valid`，没有 schema/键白名单/
   大小上限/审计/revision/CAS，且没有设置 API。无法承载可审计、可回滚的后台动态配置。
5. **桌面已加载的连接配置被丢弃**：`api_base_url`/`CHIRON_API_BASE_URL` 只加载和校验，
   生产路径始终连接内嵌回环网关；云/远程连接无配置模型。服务就绪只固定等待 10 秒，失败时主线程
   可能停在没有 client 的静态界面；关闭时存在无期限线程等待。
6. **客户端默认超时与回合约 10 倍不匹配**：客户端 `run_turn`/`run_agent` 默认 30 秒，
   网关默认回合超时 300 秒；Web 只 `ClientConfig::new(origin)`，会先中止而服务端继续运行。
7. **UI 连接/授权配置缺失与语义矛盾**：AppShell 无统一运行时配置对象；Web 只能同源；缺少 CSP；
   local-owner 登录无条件显示（远程/禁用环境点击必败）；顶栏主题/语言切换不持久化；Settings/Admin
   仍有与现有 Models/Billing 页面矛盾的“未实现”声明。

## 3. 必须保留为编译期常量（不要后台化）

- 契约/协议：路由段、HTTP 方法、事件族/版本、SSE/审批/工具语义、DTO 权限字段、schema 版本。
- 安全与加密：Argon2id/bcrypt 参数与格式、令牌/摘要格式、哈希/签名算法、CSP、TLS 校验与更新
  信任锚（证书/指纹）、登录/RBAC 不变量、路径/SSRF 的最严硬上限（可在硬上限内再做运行时限制）。
- 数据边界：迁移版本、表约束、字段编码；UI 只应重复共享契约常量或从服务端获取，不应拥有独立真相。
- 设计系统：DSH token 与几何常量（当前 258 项），以及品牌图形/字标；主题只在既有 token 集合内选择。
- 编译期注入身份：`CARGO_PKG_VERSION`、构建号/签名/证书指纹；不能变成可热更的普通设置。

## 4. 建议的统一配置架构

按作用域分层，而不是把所有东西塞进一条优先级链：

- **L0 编译期不变量**：上述契约/安全/设计常量、硬上限、默认内建值、更新信任锚。
- **L1 启动引导**：仅 `CHIRON_CONFIG_PATH`（可选）、CLI 的 `--data-dir`/`--workspace`/`--web-dir` 等
  进程级参数；用于决定配置文件、数据根、绑定地址等**启动前不可知**的值。普通产品设置不应再增加 env。
- **L2 设备/桌面配置文件**：沿用并升级现有 `config.json` 为带 schema/version 的类型化配置；承载
  模式（local/cloud）、远程 API URL、允许明文非回环策略、代理、更新偏好（检查/频道/确认）、CUA
  启用与授权偏好等。对应用户/设备可见、可导出、可校验，支持原子写与损坏恢复。
- **L3 后台动态设置**：仅管理员可改的服务端运行参数（请求/回合超时、限流、CORS、body 上限、
  local bootstrap 策略、Provider 默认项等）；存 SQLite `settings` 并补 schema/白名单/范围校验/
  revision+CAS/审计/读写权限，经管理 API 暴露；热更新项与需重启项明确标记。
- **L4 用户偏好与运行时授权**：主题/语言等 per-user 偏好；CUA/远程能力的用户同意（按设备/服务/
  用户/会话作用域）。同意不是普通配置，需独立状态机、审计、撤销/过期语义。
- **密钥**：只存引用；桌面经 DPAPI/Windows 凭据管理器解析，服务端经 KMS/secret store 解析；
  config/SQLite/API/日志永不存明文值。Provider 彻底改为 `credential_ref` 并移除 env 双轨。

配套要求：

- **配置生效可观测**：任一入口都记录/展示有效值来源（default/file/db/env）、是否需重启；
  不再出现“设了但被忽略”。
- **前端能力下发**：新增版本化 capability/config 响应（如 `/v1/meta` + `/v1/client-config`），
  下发服务端上限/能力/重启要求；客户端与 UI 不复制后端秘密规则，只保留不可突破的安全底线。
- **单调安全策略**：服务端策略只能收紧本地限制；安全相关值越界直接 fail-closed，禁止静默回退默认。
- **单一来源**：默认语言/主题、传输超时、分页、媒体限额、Provider 默认值、版本/品牌信息只定义一次，
  其余层消费或断言相等；Schema/Store/Gateway/Client/UI 间加同步测试。
- **配置 API 安全**：读到 effective values 需最小权限；写需 RBAC + 审计 + revision/CAS；未知键拒绝；
  秘密引用不返回明文；管理员不能扩大安全硬上限。

## 5. 建议实施顺序

1. **P0 止血**：让当前声明的配置真正生效或删掉假入口；统一 effective defaults；修复 Provider
   AgentService 注入门（数据库默认 Provider 不依赖 env）与密钥引用入口；CLI/桌面/客户端统一
   回合超时语义；敏感开关有明确可读状态与测试。
2. **P1 配置底座**：类型化 settings schema/校验/审计/CAS + 管理 API；L2 配置文件 v2；移除
   10 个路由路径 env 并把协议路径收回契约常量；把可运营项从 env 迁出。
3. **P2 凭据与客户端**：DPAPI/KMS secret store + `credential_ref`；ClientEndpoint 与
   ClientTransportPolicy 拆分；服务端下发 capabilities/limits；token 持久化走 DPAPI；删掉
   “任意非回环 http 可用”的默认路径。
4. **P3 生产新配置**：cloud/设备桥/CUA 同意、更新频道/签名信任/增量更新策略进入对应 L2–L4
   作用域；遵守“校验锚固定、策略可配置但有界”。
5. **P4 收口**：删除退役 env/文档/测试夹具，补无 env 启动验收、配置热更新/重启行为测试、
   所有 env 的处置清单和 CI 守卫；旧栈按 PRD §11 门禁另批清理。

## 6. 需要进一步确认的边界

- 远程连接的云端后端来源（旧 Go/Python / 新 Rust `chiron-server` / 其他实例）——见远程设计报告，
  这是生产云端能力的硬前置。
- 哪些 L3 参数允许热更新，哪些必须重启（建议：绑定、数据根、模式、TLS/信任锚、更新通道需重启；
  超时、限流、CORS、Provider 默认项、CUA/更新偏好可热更新）。
- 桌面新数据根是否与旧 Electron 目录彻底分离；是否保留旧 `CHIRON_*` env 的兼容读取窗口。
- CUA 同意粒度（once/session/permanent）、是否支持设备本地二次验证、offline/isolated 下是否整批拒绝；
  cua-driver 最小集约 58.5MB 与安装包目标冲突的处理。
