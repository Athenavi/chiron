# Chiron UI 页面配置审计（gpui-kit）

- 审计日期：2026-12-30
- 分支 / HEAD：`gpui-kit` / `1068f37`
- 快照说明：基于**当前工作树**审计；审计开始时 `pages/market.rs`、`pages/models.rs`、`pages/profile.rs`、`shell/page_host.rs` 已有未提交改动，本报告读取的是含这些改动的工作树。
- 范围：`rust/crates/chiron-ui/src/pages/**` 的 16 个页面模块及 `mod.rs`，以及 `rust/crates/chiron-ui/src/shell/page_host.rs` 中页面创建、槽位、同步逻辑（不含测试）。为核对重复限额，只读对照了 `chiron-client`、`chiron-store`、`chiron-gateway`、`chiron-engine` 中相关定义。
- 不在范围：Chat 页面本体（`chat.rs`，仅核对了 Home 复用的两个辅助函数和 `SESSION_TITLE_MAX_CHARS`）、其余 shell 文件（仅 PageHost 的页面注入）、旧栈。
- 方法：只读代码检索和阅读；未启动浏览器/CUA、未运行 cargo/测试、未修改任何代码或文档（仅新增本报告）。视觉与交互只验证到源码层。
- 优先级：**P0** = 生产阻断/硬编码敏感信息/绕过安全边界；**P1** = 生产前应处理，当前用户可见错误或核心运营配置绑定在页面代码；**P2** = 漂移风险、一致性和体验治理项。

## 计数摘要

| 项目 | 数量 |
|---|---:|
| 审计发现（C + L + V + A，去重后行动项） | **19** |
| P0 / P1 / P2 | **0 / 8 / 11** |
| 覆盖页面模块（另有 `mod.rs`） | **16** |
| 页面 + PageHost 生产代码中的环境变量读取 | **0** |
| 生产代码中的外部 URL、文档、GitHub、下载、更新地址 | **0** |
| 生产代码中的轮询 / sleep / 自动重试计数 / 硬编码请求超时 | **0** |
| 生产代码中的硬编码 Provider/模型包/默认模型/默认 base URL | **0** |
| 生产代码中的静态示例用户、价格、币种或种子数据 | **0** |

结论先说：页面层没有发现“硬编码凭据或远程地址”这类 P0；模型、知识库、技能、Agent 等页面的多数 API 与核心限额已经通过注入的 `ChironClient` 和共享常量接线，整体没有大量环境变量。主要问题不是 env 太多，而是**页面各自拥有一份默认值、字符串和校验策略，PageHost 没有统一配置入口**；运营想改分页、时间窗或功能可见性时，仍然必须改源码、重建并逐页改文案。

## 1. 范围、方法与已确认的正向事实

### 1.1 已确认不需要再“找硬编码”的部分

- `pages/**` 的生产代码没有读取 `std::env` / `env!`；检索只命中测试里的 `std::env::temp_dir()`（`media.rs:4657`）和 Models 页面提示中作为**示例**的环境变量名（`models.rs:1087-1089`）。
- 页面不发裸 HTTP 请求，也不直接拼 API URL；全部通过 `Arc<dyn ChironClient>` 数据源。Models 中的 `http://`/`https://` 只用于校验用户填写的 Provider base URL 以及测试夹具（`models.rs:276-296`）。
- 页面没有生产用文档链接、GitHub 链接、下载地址、更新服务器或远程市场地址；Market 明确读取部署级本地索引，远程索引未实现（`market.rs:5-18`）。
- 页面没有轮询/`sleep`/`timer`/自动重试循环/重试次数；刷新和重试都是显式用户动作，或宿主显式调用。没有发现硬编码请求超时或退避；请求超时属于注入的客户端/传输配置。
- Home 不硬编码会话或用量示例数据；Billing 不显示假金额；Memory/Skills/Media 等空态是真实空态。生产代码中未发现 `example.com`、假用户或预置条目；这些只出现在测试模块。
- 颜色没有 hex/rgb 字面量，页面通过 `DshPalette` 取色；字号、间距、圆角大多数走 `crate::dsh_tokens`。不主张把这些设计值搬到后台。
- Settings 的主题/语言是真实服务端偏好（`UserPreferences`），不是页面内写死；Models 的 Provider 列表、默认 Provider、模型和 base URL 都来自网关注册表，未发现内置 OpenAI/Anthropic/DeepSeek 预设或默认模型清单。
- Agents、Skills、Knowledge、Media、Profile 显示名等字段已经直接复用 `chiron-client` 的共享限额常量（详见第 3 节）；这是应保持的模式。

### 1.2 不在页面里硬编码、已由客户端/网关负责的项

- 媒体上传的 base64 包装和请求体预算不在页面中硬编码；用户消息里提到的 `707144` 在当前工作树**没有字面量命中**，当前网关由 `MEDIA_UPLOAD_BODY_MAX_BYTES` 等常量计算（`chiron-gateway/src/media.rs:65-72`）。页面只校验 512 KiB 原始内容，不应复制 body 预算。
- 请求总超时、连接超时、响应体上限的配置在 client/gateway；页面没有自己的超时/重试默认值。这部分属于客户端/网关审计，不应下放给页面。
- Chat 本体的输入和消息长度不在本次范围；页面范围内唯一的 48 KiB 消息上限是 Agents 页的运行消息（见第 3 节）。

## 2. 硬编码配置表

> “当前如何改变”默认指**只能改源码并重建**；页面中的 `pub const` 也只是跨模块常量，不是运行时配置。目标键是建议契约名，尚未存在。`C-01` 至 `C-11` 共 11 项。

| ID | 位置 | 当前值 / 行为 | 现在如何改变 | 目标来源 / 建议键 | 优先级与备注 |
|---|---|---|---|---|---|
| C-01 | `pages/home.rs:74,263`；`agents.rs:123,1393`；`skills.rs:91,936`；`market.rs:75,421`；`memory.rs:85,951`；`notifications.rs:48,328`；`knowledge.rs:39,820,962`；`media.rs:63,91`；`admin.rs:344,347`（经 `chiron-client/src/admin.rs:18-24,115,199`） | 所有列表每页条数固定为 20；Admin 用户/审计查询沿用客户端的 50 条默认。Knowledge/Media 至少复用了 client 常量；其余六页各自在文件内写 20。 | 修改对应页面常量（或 client 常量）并重建。因为页面把 `limit` 显式发给网关，只改服务端“默认分页”不会改变这些页面。 | 一个统一的产品/运营配置，如 `ui.pagination.default`（必要时按资源覆写）；或由网关下发/契约化默认值，页面接受服务端默认。 | **P1**。同一运营旋钮被复制到至少 9 个页面数据源；分页是 UX/性能旋钮，不是安全不变量。 |
| C-02 | `pages/home.rs:76-77,647-649,413-418`；固定文案 `home.rs:1995,1997,2013,2015,2031,2033` | Home 用最近 7 天查询 Token 用量；`refresh_with()` 可被宿主传入任意窗口，但三语标题/空态仍写“最近 7 天 / Last 7 days / آخر 7 أيام”。 | 改 `HOME_USAGE_WINDOW_MS` 并重建；改窗口还必须同步改 6 条翻译。当前 PageHost 没有传入自定义窗口。 | `ui.usage.home_window_days`（或使用服务端回显窗口）并由同一值生成文案；时间查询与展示文案共用一个来源。 | **P1**。已有“宿主自定义窗口”的 API，却无法正确显示自定义窗口；这是未来配置化时必然踩到的错位。 |
| C-03 | `pages/billing.rs:75-79,511-520,894-898,954` | Billing 固定提供“全部 / 近 7 天 / 近 30 天 / 自定义”，初始选“全部”；7/30 天跨度与标签、说明都是页面常量。 | 改 `USAGE_WEEK_MS`/`USAGE_MONTH_MS` 及三语文案并重建；服务端不能决定可选区间。 | 低优先：若确属可运营产品项，用 `ui.usage.ranges` + `ui.usage.default_range`；否则明确保留编译期产品常量，不为它增加配置层。 | **P2**。与 Home 的 7 天默认并不统一（Home 固定 7 天，Billing 默认全部）；这是产品默认值分裂，不只是文案问题。 |
| C-04 | `pages/notifications.rs:55-66` | 未读数 0 不显示；超过 99 显示 `99+`，阈值写在页面函数里。 | 改函数并重建；页面读取真实 `unread` 后自行格式化。 | 视觉/品牌常量优先；只有白标或多品牌确需不同阈值才用 `ui.notifications.badge_max`。 | **P2**。纯展示阈值，不建议为它引入通用后台配置。 |
| C-05 | Home 复用 `chat.rs:2620-2634`（`home.rs:1356`）；另见 `admin.rs:1205-1212`、`billing.rs:600-612`、`media.rs:1906-1914`、`notifications.rs:1666-1675` | UTC 时间格式至少 5 份实现：UTC `YYYY-MM-DD HH:MM` 或带秒；没有用户/租户时区或本地化日期格式。Admin 还把负时间戳截为 0，其它实现保留负值。 | 改各格式化函数并重建；Notifications/Media/Admin 不读取偏好时区。 | 抽成一个共享展示工具；若要跨时区运营，再把显示时区/日期格式放入用户或运行时偏好（如 `user.timezone`、`user.date_format`）。UTC 统计语义保留在服务端。 | **P2**。显式 UTC 是当前一致的安全选择，但多份实现已产生细节分歧；不要为格式化增加 env。 |
| C-06 | `pages/billing.rs:876-891,1089-1092` | Billing 固定宣称“只有 Token 用量 / 未配置价格 / 无价格表、币种或预算”，这是静态能力陈述，不是服务端 capability。 | 只能改页面文案和逻辑；服务端即使将来提供定价，页面也不会自动出现价格能力。 | 后端下发 `features.pricing` / 定价摘要或明确 `pricing_available=false`；页面按 capability 决定是否展示固定说明。 | **P2**。当前文案真实，问题在于把“现在没有”写死成产品承诺；不是要求立即做计费。 |
| C-07 | `pages/workbench.rs:126,164,202` | 提示“预览上限 512 KiB”，但页面没有引用实际 `READ_FILE_MAX_BYTES`（`chiron-engine/src/workspace.rs:45` 为 `512 * 1024`）。 | 改提示文案并重建；改引擎常量不会同步提示。 | 由共享契约常量生成文案；或服务端文件结果中的真实限制。该值属于安全/资源上限，保留编译期，不做后台旋钮。 | **P2**。当前数值一致；属于限额文案漂移。 |
| C-08 | `pages/login.rs:1047-1086`；控制器入口 `login.rs:448-455`；提示 `login.rs:1545` | 无论部署是否允许 loopback local-owner 登录，登录表单始终显示并启用“本地 owner 登录”按钮；只有点击后才通过失败说明不可用。`LoginPage` 构造仅收到 client/theme/lang（`page_host.rs:437-440`）。 | 只能改登录页；没有登录方式 capability 或配置传给 LoginPage。 | 未认证的启动响应下发 `auth.methods`（例如 password / local_owner 及 local_owner 的可用性）；Shell 在创建 LoginPage 时注入。不可用时隐藏或禁用按钮并给出原因。 | **P1**。当前会让远程部署或禁用本地登录的部署展示一个必然失败的动作；这是“暴露了但不可配置/不可判定”的功能入口。 |
| C-09 | `pages/settings.rs:50,1861-1865`；`pages/admin.rs:15-17,1105-1107` | Settings 宣称“Provider 配置目前没有真实后端支持”；Admin 把“Providers / 模型密钥池、价格与用量管理”归入“尚未实现”。但 PageHost 已创建独立 Models 页（`page_host.rs:381-394`）和 Billing 页（`page_host.rs:220-230`），Models 已能管理 Provider 与默认 Provider。 | 只能改静态文案；不读取当前路由/功能开关，也不会随功能上线自动更新。 | 移除跨页面的静态能力断言，或从后端 capabilities 派生帮助/导航；不把“是否实现”做成每页手工字符串。 | **P1**。生产界面当前直接自相矛盾：Models 可操作，Settings 却说不支持 Provider 配置。 |
| C-10 | `pages/agents.rs:35-43,620-627`；保存路径 `agents.rs:377-435` | Agent 编辑表单可保存 `model` 和 `tools`，但运行时不会按 Profile 切换模型或使用工具白名单；页面文案也承认“仅保存”“不会生效”。网关执行路径只把字段落库（`chiron-gateway/src/agents.rs:17-18,371-372,447-448`）。 | 要改变行为需后端运行时支持；要隐藏字段需改页面。配置本身不会影响运行，因此改数据库/环境变量也无运行效果。 | 由服务端 capability（如 `agent_profile.model_policy`、`agent_profile.tool_policy`）决定是否显示这两个字段；在运行时真正支持前隐藏输入，避免让用户以为配置已生效。 | **P1**。虽已明确警告，仍是“可保存但不生效”的死配置；尤其 `tools` 容易被误解为授权/白名单。 |
| C-11 | `pages/media.rs:103,2310`；共享类型在 `chiron-client/src/media.rs:31-37` | 浏览器文件选择器 `accept` 另写死为 `image/png,image/jpeg,image/webp,image/gif,text/plain`，没有从已经导入的 `MEDIA_ALLOWED_TYPES` 派生。 | 改 `MEDIA_PICKER_ACCEPT` 并重建；如果客户端/网关增删 MIME，选择器会不同步。 | 由共享 `MEDIA_ALLOWED_TYPES` 生成 accept 字符串（只做选择提示；最终仍由 magic bytes 与服务端校验）。 | **P2**。属于安全白名单的 UI 镜像；类型白名单应保留编译期，不能后台放开。 |

### 2.1 额外观察（不单独计数，不主张后台化）

- Home/Login 的产品名、字母标和 Hero 文案是品牌/编辑内容：Login 的字母标是直接写的 `"C"`（`login.rs:918`），Home 文案在 `home.rs:1986-2036`。除非明确要求白标/多品牌，它们应保留为编译期品牌与翻译资源，不需要配置层；如将来要白标，应作为品牌资源包/设计 token 处理，而不是 `CHIRON_*` 环境变量。
- `Settings/Admin` 的“未实现功能”清单及 Plugins 的“MCP/OAuth 未实现”说明都是静态路线图文案（`plugins.rs:19,738` 等）。本报告只把已与实际页面矛盾的 Settings/Admin 单独列为 C-09；其余在相关功能上线时需要同步清理，避免成为新的假陈述。
- Notifications 的内容列最大宽度为 860，Home/知识库等为 960，Settings/Profile/Models 为 720；它们见第 4 节 V-01。

## 3. 重复限制、策略与不一致

### 3.1 当前归属判断

| 类别 | 建议归属 | 理由 / 本仓库例子 |
|---|---|---|
| 安全与输入不变量 | **共享编译期契约 + 服务端最终校验**（理想是同一 contract crate 的常量/校验函数） | 48 KiB 消息、512 KiB 媒体、32 KiB 知识正文、16 KiB 指令、模型数量/名称、密码策略、MIME 允许列表。不能因为“可运营”把这些做成后台可调上限，否则客户端与服务端可被配置成互相不接受。 |
| 协议枚举、角色、状态码 | **共享契约常量** | `ADMIN_ASSIGNABLE_ROLES`、角色常量、通知 kind、模型 Provider kind、格式常量。页面应 import，不应另写字面量。 |
| 产品/运营默认值 | **服务端动态配置或后台下发**（页面只消费） | 每页条数、用量默认窗口、是否启用价格/多品牌、默认时区/日期格式、可运营的功能开关。不是安全边界，不应藏进 env。 |
| 连接引导与更新地址 | **本地配置文件 / OS 设置 + 编译期安全默认**（必要时本地覆盖） | API base URL、remote/local 模式、更新通道必须在“连上服务端”之前存在，不能依赖服务端下发；页面不应读 env。 |
| 设计 token 与文案 | **编译期 token / 资源表** | 调色板、字号、间距、圆角、图标、翻译。页面颜色已全部经 palette；视觉值不应逐个后台化。 |

### 3.2 限额与页面本地校验对照（基线核对，不计入 19 条发现）

| 主题 | 页面 / 当前用法 | 客户端 / 后端事实 | 结论 |
|---|---|---|---|
| Agent 草稿与运行 | `agents.rs:97-99,377-401,456`：直接 import `AGENT_*` 常量并用于本地校验；运行消息 48 KiB | `chiron-client/src/agents.rs:23-47` 与 store/gateway 同名常量一致；运行消息对应 `chiron-gateway/src/config.rs:35` 与 `agents.rs:569` | **页面用法正确**。跨 crate 仍按值复制（L-04）；提示文案中的数字是另抄的（L-05）。 |
| Skill 草稿 | `skills.rs:93-95,333-352`：使用 client 的 64/280/16 KiB/8 标签/32 字符常量；启用上限 8、单回合 8 KiB 只在说明文字中 | client `skills.rs:15-38` 与 store/gateway 一致；`SKILL_CONTEXT_MAX_BYTES` 在网关 | **页面用法正确**。不在本地计算启用数量，由服务端 409 兜底；文案漂移见 L-05。 |
| Knowledge | `knowledge.rs:39-42,1235-1243,1351-1355,1683-1690` 直接 import 并使用 200/1000/32 KiB/8 标签/32 字符/300 字符等常量 | client `knowledge.rs:16-42` 与 store 定义一致 | **良好范例**。仍依赖 client/store 两份契约（L-04）。 |
| Media | `media.rs:63,183,190,299,313,583,593,690` 使用 client 的 512 KiB/255 字符/20 页/类型白名单；文件选择 accept 另写（C-11） | client `media.rs:21-37` 与 store/gateway 一致；上传 body 预算不在页面（gateway `media.rs:65-72`） | 大小/类型校验一致；“选择器 MIME 串”是唯一页面内重复；body 预算无页面硬编码。 |
| Memory 内容/标签/会话 | `memory.rs:89-93` **自行定义** 4000/16/48/100/200，内容/标签校验用本地常量（298-315），会话超过 200 字符返回 `SessionRequired`（331-333），标签解析不拒绝控制字符（273-290）；`MemoryScope::User` 时仍先检查会话长度 | client `memory.rs:15-23` 导出 20/100/4000/16/48（其中 100 是分页上限）；store `memory.rs:29-43` 另定搜索 100、内容/标签 4000/16/48；网关查询/清空会话长度 200 在 `memory.rs:312,566` 为字面量；store 标签拒绝控制字符（`memory.rs:427-430`） | **不一致，L-01（P1）**。当前值多数相同，但校验路径和行为已不同。 |
| Models Provider 表单 | `models.rs:276-360`：名称 100、env 名 64、模型 200/32 均为字面量；没有 2048 字符 base URL 上限；只做本地前置校验 | store `models.rs:23-33` 定义 100/2048/64/32/200/8192，并有服务端校验（397-520） | **本地校验镜像不完整，L-02（P1）**。需 import 共享常量，不能后台放开。 |
| Profile 显示名 / 密码 | 名称使用 client `PROFILE_NAME_MAX_CHARS`（`profile.rs:52,1495`）；密码 8–128 字节与四类字符校验是页面本地常量 + 函数（`profile.rs:84-87,1502-1539`） | 网关 `auth.rs:110-186` 有相同规则和常量；client 只把 8–128 写在注释（`client.rs:95`） | 名称正确复用；密码策略是完整镜像（L-03，P2，安全相关，当前值一致）。 |
| 会话标题 200 | Home 新建会话只 `trim()` 后发请求（`home.rs:438-443`），没有本地长度校验；Chat 已有 `SESSION_TITLE_MAX_CHARS=200` 与本地校验（`chat.rs:575-576,1635`） | 网关 `config.rs:442` / `session.rs:648-658` 上限 200 | **L-06（P2）**：同一标题在不同入口行为不一致；Home 依赖服务端拒绝并落入通用错误。 |
| 角色 / 权限 | Admin 使用 `ADMIN_ASSIGNABLE_ROLES` 与角色常量（`admin.rs:49-51,601,1175-1200`）；页面只在服务端确认后更新用户行 | client `admin.rs:18-47` 定义角色；网关 403/409 为最终裁决；无法依据 `canManage` 自行授权 | **正确**。角色/权限应继续保留共享编译期契约与服务端强制，不做后台可改枚举。 |
| 分页 20 / 50 | 见 C-01；Home 20、Agents 20、Skills 20、Market 20、Memory 20、Notifications 20；Knowledge/Media 通过 client 常量 20；Admin 通过 client 查询默认 50 | 网关相应默认值也是 20 / 50 / 100（最大值）；页面显式发送 limit | **C-01（P1）**。产品默认值的复制面最大，优先收敛。 |

### 3.3 逐项结论

- **L-01（P1）Memory 本地限额与校验分叉**：页面自行定义了 5 个值；其中 4000/16/48 本可直接复用 client 常量，搜索 100 和会话 200 在 client 没有导出（store/gateway 各自有字面量）。更实质的是行为差异：会话 ID 超长被映射成“会话级记忆需要一个有效会话 ID”，而不是“过长”；`scope=user` 时也会先因遗留的长会话输入失败，和“user 作用域忽略会话输入”的说明（`memory.rs:318`）不一致；标签解析允许服务端会拒绝的控制字符。建议直接复用 client 常量，新增独立的 `SessionTooLong` 错误，按 scope 分支执行会话校验，并与 store 的标签规则共用或对齐控制字符检查。
- **L-02（P1）Models Provider 表单限额**：100/64/200/32 四个数值在 UI 和 store 各写一份；`PROVIDER_BASE_URL_MAX_CHARS = 2048` 在 UI 完全没有本地限制，base URL 在超过 2048 字符后才由服务端拒绝。URL 的 scheme/空白/query/credential 检查在 UI 比 store 更严格，这是合理 UX 差异，但必须和长度等硬上限使用同一契约，否则会出现“UI 放行、服务端 400”或“服务端放宽、UI 永远不放行”。
- **L-03（P2）Profile 密码策略镜像**：8–128 UTF-8 字节和大小写/数字/特殊字符的判定在页面完整复制了网关逻辑（包括特殊字符判定）。当前两边一致，但属于安全策略双写；如果以后改口令策略，必须同时改两处，且客户端不能降低服务端安全边界。建议把规则放在共享 auth contract（或让服务端返回不可变 policy DTO）；若将来做“可运营的密码策略”，也必须是服务端权威下发而非本地环境变量。这不是建议把密码策略做成普通后台旋钮。
- **L-04（P2）跨层限额契约仍靠复制**：页面层已正确 import client 常量，但 client 又按值镜像 store/gateway：Agent（`client/src/agents.rs:23-47` 对 `store/src/agents.rs:34-52`，消息另对 `gateway/src/config.rs:35`）、Skill（`15-38` 对 `30-52`）、Knowledge（`16-42` 对 `32-58`）、Media（`21-37` 对 `39-55`）、Memory（`15-23` 对 `29-43`）、Profile 名称（`client/src/client.rs:62` 对 `gateway/src/auth.rs:111`）。当前值一致，未发现页面层超出这些值；风险在下次调整时漏改一处。建议把安全/协议不变量集中到共享 contract crate 或生成式 schema，而不是继续增加同名副本。
- **L-05（P2）限额数字写进三语说明**：Agents（`agents.rs:618-685`）、Skills（`skills.rs:500-532`）、Knowledge（`knowledge.rs:1837-1868`）、Media（`media.rs:1684-1793`）、Workbench（C-07）等把 100/32/48 KiB/16 KiB/512 KiB/255 等直接写进翻译表。即使本地校验用了常量，限额变化后说明仍会误导。建议 i18n 用占位符从共享常量格式化；这些说明无需成为后台配置。
- **L-06（P2）Home 会话标题未复用的 200 字符契约**：`CreateSessionRequest` 发请求前没有使用 Chat 已有的 `SESSION_TITLE_MAX_CHARS`，也没有对应的本地错误。应复用一个共享的标题规则（最好客户端也校验请求 DTO），而不是让 Home 重写一份 200 数字。

## 4. 保留常量、设计 token 与视觉常量

### 4.1 应继续编译期化的值

- 输入/资源上限和认证策略：消息、媒体、知识正文、Agent/Skill 指令、名称、标题、标签、模型列表、密码；属于安全或持久化不变量，不能为了“运营可调”下放给后台或 env。服务端必须仍是最终裁决方；本地校验只做 UX。
- 角色集合、通知类型、Provider kind、知识格式、MIME 类型等服务端枚举：沿用共享常量；角色/权限不能由页面或普通后台表单定义。
- 设计 token：颜色、字号、间距、圆角、图标继续用 `DshPalette` / `dsh_tokens`。本次页面颜色没有发现 hex/rgb 字面量；不建议把所有尺寸都配置化。
- 品牌、翻译、静态 HTM/说明（除已过时的功能声明）：默认可编译期；若产品要做白标或多租户品牌，再走品牌资源/capability，而不要为每个字符串建后台字段。

### 4.2 V-01（P2）内容列和面板尺寸未复用 token，且已分散

| 重复值 | 位置 | 现状 / 风险 |
|---|---|---|
| 960 px 内容列 | `home.rs:80`、`knowledge.rs:69`、`agents.rs:125`、`market.rs:77`、`memory.rs:87`、`media.rs:89`、`plugins.rs:75`、`admin.rs:74`、`billing.rs:73`、`skills.rs:93` | 10 个页面各自定义；`dsh_tokens.rs:558` 已有 `DSH_CONTENT_COLUMN_MAX_WIDTH = 880.0`，但页面未使用。 |
| 720 px 内容列 | `settings.rs:80`、`models.rs:57`、`profile.rs:75` | 3 个“设置类”页面各自定义。 |
| 860 px 内容列 | `notifications.rs:51` | 与 960/720 并行，实际设计意图未在 token 中表达。 |
| 状态/卡片尺寸 | 40/44 px 图标容器、320 px 状态面板最小高度、14 px 卡片内边距、48/560/640 px 卡片与详情宽度等多页重复（例如 `media.rs:93-101`、`notifications.rs:51-53`、`plugins.rs:75-79`、`market.rs:77-81`、`home.rs:80-83`、`login.rs:82`） | 不影响运行时配置正确性，但会随视觉变体漂移；应由现有/新增 layout token 统一，而非后台配置。 |

建议：由设计 owner 判断 960/860/720 是否为有意变体，并统一为语义 token（如页面列、设置列、弹窗列、状态面板高度）；不要把列宽或图标尺寸做成运营配置项。PageHost 的 fallback 卡片也有 `max_w(px(420.0))`、24/44 等裸值（`page_host.rs:690-716`），属于同一类视觉治理，不建议纳入本报告的配置发现。

## 5. 页面配置的现有注入方式与接入建议

### 5.1 当前注入

`PageHost` 只有页面实体槽位与 `skills_stale` 标记（`page_host.rs:52-110`），创建页面时传递的只有 client、主题、语言/调色板；事件订阅仅用于未认证跳转、跨页数据失效或观察未读状态：

| 页面组 | 构造输入（PageHost） | 备注 |
|---|---|---|
| Home | `client, DshTheme, Lang`（`page_host.rs:172-178`） | 常量只能在页面/客户端源码中改；`HomeEvent` → `open_or_refresh_chat_session`（789-905） |
| Settings | `Some(client), ThemeName, Lang, cx`（188-201） | 自己加载并保存 `UserPreferences`；仅主题/语言，没有页面/运营配置 |
| Billing | `with_client(client, DshTheme, Lang)`（220-229） | 页面可注入 clock 构造器（`billing.rs:2177-2184`），PageHost 未注入自定义 clock |
| Agents / Skills / Knowledge / Memory / Media | `client, DshTheme, Lang`（266-343、413-426） | 无配置对象；Skills 的失效标记由 Market 事件驱动 |
| Workbench | `Some(client), DshTheme, Lang`（232-240） | 支持 `set_client`，但不接受限制/窗口等参数 |
| Notifications / Plugins | `Some(client), DshPalette, Lang`（243-263、345-358） | 未读 label 用于侧栏；Plugins 只在自身读取 `PluginsInfo.capabilities`（`plugins.rs:483-494,1384-1387`），这是现有 capability 门控的良好先例 |
| Market / Models / Admin / Profile / Login | `client, ThemeName, Lang`（204-217、361-411、430-449） | 没有 capability/config；Login 不知道部署是否允许 local owner 登录 |

主题/语言同步在 `page_host.rs:454-662` 逐页调用 setter；**没有**任何配置版本、配置刷新、能力发现或失败回退的注入路径。页面虽各自拥有 `refresh()`/`ensure_loaded()`，那是数据刷新，不是配置刷新。当前这个缺口是 **A-01（P1）**：功能可用性、登录方式与运营默认值无法由 Shell 统一下发或变更；新配置项只能继续加到各页面常量或构造函数中。

### 5.2 建议的配置分层（不实现）

1. **连接引导（连接前）**：`connection` 配置放本地配置文件/OS 设置，如 `connection.api_base_url`、`connection.mode`（local/remote）、`update.channel`/`update.url`。这是先有鸡还是先有蛋的问题，不能从被连接的网关读取 API URL。页面不读文件/env；由 desktop/web 启动层解析后注入 Shell。
2. **服务端启动/能力信息（未认证可用）**：新增一个只返回非敏感信息的 bootstrap（例如 `/v1/bootstrap`）或扩展现有未认证响应，至少包含 `auth.methods`（password、local_owner 及是否可用）、产品/功能可见性、品牌和公共默认值。Login 在创建前消费 `auth.methods`，不再无条件显示 local owner 按钮（解决 C-08）。不要让 bootstrap 返回密钥、文件路径或内部策略。
3. **已认证的运行时策略**：服务端配置（数据库/后台编辑或配置文件引用）提供只读版本化快照，例如：`ui.pagination.*`、`ui.usage.home_window_days`、`ui.usage.ranges/default_range`、`ui.timezone`、`ui.notifications.badge_max`（可选）、`branding.*`、`features.*`、`capabilities.*`。带 revision/ETag；非安全项允许回退到内置默认，安全/权限项失败时关闭（fail-closed）。
4. **用户偏好**：沿用 `/v1/preferences` 的 `theme`/`language`；若需要，再扩展 `timezone`、`date_format`、列表密度等。不要把主题/语言改成每页常量。
5. **编译期契约与设计 token**：第 3、4 节的安全/协议常量、角色、MIME、状态枚举、颜色/字号/间距。它们不属于后台编辑面。

### 5.3 UI 入口与 PageHost 接法建议

- Shell 在启动时持有 `UiRuntime`（或等价对象）：`client`、`theme/lang`、`Arc<UiPolicy>`、连接/更新接口。`PageHost` 创建页面时传入 `PageContext { client, theme, lang, policy }`（或只给需要的字段），并提供 `apply_policy(new_revision)` 统一广播；页面通过统一 context 读取，不再各自拉配置或读 env。A-01 建议把“只有 client/theme/lang”升级为可版本化上下文，而不是每页新增一组 setter。
- 页面只消费与其页面相关的 section；可选字段缺失/未知版本时使用文档化的安全默认。配置更新时，分页/时间窗类页面可直接更新；已加载数据是否需要清缓存由页面按 revision 决定，避免 render 内重复请求（延续现有 Skills 失效标记的思路）。
- `PageHost` 与导航门控：feature/capability 决定导航项和页内动作是否展示；**服务端仍必须执行权限校验**。例如 C-10 的 Agent 模型/工具字段只在服务端 runtime 真正支持时显示；C-08 的按钮按 `auth.methods` 显示。
- 建议的具体 UI 落点：
  - **Settings → 连接 / 关于与更新**：显示当前 API 地址/模式（run-time 只读状态）、更新通道、检查更新、版本号；配置入口按权限显示，不能把凭据或完整内部 URL 暴露给普通用户。远程模式/API URL 属于连接层的本地配置，不属于普通账户设置。
  - **权限/集成页或 Plugins/Agents 页内的明确授权区**：CUA/远程控制等高风险能力必须有独立、可撤销、带作用域与对象说明的授权流程。服务端负责签发/撤销授权，UI 显示当前授权和撤销入口；不是普通 feature flag，也不应通过环境变量静默开启。当前本审计范围内没有现成的 CUA 授权 UI 入口，需后续新增，不能误称为已有配置。
  - **管理后台的运行配置**：只有 owner/admin 可编辑非安全产品策略（分页默认值、用量窗口、功能可见性、品牌）；保存走审计日志与版本，不直接写 env。安全/协议常量没有编辑入口。
- 只把**真正需要运营调整**的值放进动态层：C-01、C-02（以及确需时的 C-03/C-04）、C-05 的显示时区、C-06 的价格能力、C-08 的登录方式发现、C-09/C-10 的能力可见性。不要为默认文案、全部颜色字号或每个限额增加配置键。下文目标键只是建议语义，不是现有 API。

### 5.4 最小化环境变量的边界

页面层目前已经不读 env，这是正确方向；剩余建议是：

- 不再新增 `CHIRON_UI_*`；连接引导放本地配置，产品/运营项放服务端配置，安全和协议常量留代码。
- Provider 的 `api_key_env` 仍是**凭据引用**，不是普通可运营配置；它只接受大写环境变量名、不保存明文是有意的安全边界（`models.rs:298-308`、store `models.rs:462-488`）。如果生产要减少“密钥 env”，应另行设计 secret manager/文件引用的凭据引用类型；不要把明文 key 搬进 Models 表单或数据库，也不应为了最小化 env 取消服务端二次校验。
- 需要保留的基础设施引导（例如 DB/服务绑定凭据等）不由页面消费；本报告不把这类 secret/env 治理算作页面配置缺口。

## 6. Top 10（按优先级）

| 排名 | ID | 级别 | 发现 | 建议动作 |
|---:|---|---|---|---|
| 1 | C-08 | P1 | 登录页无条件暴露 local-owner 登录，远程/禁用部署只能点击后失败 | 启动能力下发 `auth.methods`，LoginPage 按能力隐藏/禁用；服务端继续强制 loopback 与开关 |
| 2 | C-09 | P1 | Settings 说 Provider 配置无后端、Admin 说 Providers/价格未实现，实际 Models/Billing 页面已存在 | 立即清理互相矛盾的静态说明；后续由 capability/路由驱动可见性 |
| 3 | C-10 | P1 | Agents 的 model/tools 可保存但运行时完全不用，工具字段容易被当作白名单 | 运行时支持前隐藏字段；支持后由服务端能力位决定显示 |
| 4 | L-01 | P1 | Memory 本地复制限额；会话超长/ user 作用域行为错误，标签控制字符校验与服务端分叉 | 复用 client 常量、新增独立错误、按 scope 校验、对齐标签规则 |
| 5 | L-02 | P1 | Models 表单限额 100/64/200/32 复制，缺 2048 URL 上限，服务端和 UI 可漂移 | 从共享 Provider 契约导出常量与校验，保留编译期上限 |
| 6 | A-01 | P1 | PageHost 只注入 client/theme/lang，无统一配置/能力/刷新入口 | 引入 PageContext/UiPolicy 与版本化刷新；分页、时间窗等从该入口下发 |
| 7 | C-01 | P1 | 至少 9 个页面列表的每页条数各自硬编码 20（Admin 50），显式发送使服务端默认失效 | 收敛为一份 `ui.pagination.default` 或服务端契约默认值 |
| 8 | C-02 | P1 | Home 用量固定 7 天且 6 条三语文案也写死；`refresh_with` 不能正确反映自定义窗口 | 窗口与文案同源，或服务端回显窗口；避免多处常量 |
| 9 | L-03 | P2 | Profile 完整复制密码策略，当前一致但安全策略双写 | 抽共享 auth policy 或服务端只读策略；不要在页面再建第二份规则 |
| 10 | L-04 | P2 | client 与 store/gateway 对 Agent/Skill/Knowledge/Media/Memory 等安全限额按值复制 | 以共享 contract 常量为唯一来源，加边界一致性测试；页面继续 import 该来源 |

## 7. 复核清单与限制

- 已逐一覆盖：Home、Chat 入口（Home → PageHost 事件）、Workbench、Knowledge、Memory、Skills、Agents、Plugins、Market、Media、Notifications、Billing、Models、Profile、Settings、Admin、Login，以及 PageHost 的页面槽位、创建、认证/主题语言同步。
- 已核对的主要跨层文件：`chiron-client/src/{agents,skills,knowledge,media,memory,models,admin,workspace,protocol,config,plugins}.rs`（按需要）、`chiron-store/src/{agents,skills,knowledge,media,memory,models}.rs`、`chiron-gateway/src/{agents,memory,media,notifications,preferences,workspace,auth,config}.rs`、`chiron-engine/src/workspace.rs`。
- 未执行：cargo 构建/测试、真实窗口或浏览器验证、CUA 操作。`gpui-kit` 当前工作树在审计开始时已有多处未提交修改，本报告不把它们视为本次改动，也没有修改任何代码。
- 本报告只新增 `reports/config-audit/ui-pages.md`；没有改其它文件、CI、文档或提交。
