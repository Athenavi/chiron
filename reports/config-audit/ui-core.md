# Chiron 核心 UI 与 Web 配置审计：环境/构建注入、硬编码值、保留常量与消费入口

- 仓库：`D:\desket\compare\chiron`，分支 `gpui-kit`，HEAD `1068f37`（快照 2026-12-30）
- 范围：`rust/crates/chiron-ui/src/**`（**排除 `pages/**`**；包含 shell、components、chat、theme/tokens、i18n、icons、lib）、`rust/crates/chiron-web/src/**`、`chiron-web` 的 `web/index.html` / `scripts/build-wasm.ps1` / `assets/fonts` / `Cargo.toml`、`chiron-ui/Cargo.toml` 与 workspace Cargo 元数据；为核对安全头、同源规则和配置入口，旁证读取了 `chiron-cli/src/web.rs`、`chiron-desktop`、`chiron-client`、`chiron-gateway`、`chiron-store`、`chiron-contract` 的少量接线点（不对它们下完整结论）。
- 方法：只读搜索与阅读；未运行 `cargo`、未启动浏览器/CUA、未读取或输出任何 `.env`/凭据值、未修改代码/CI/其他文档、未提交。本报告是本次唯一新增文件。行号按当前工作树；其中 `chiron-ui/src/chat.rs`、`shell/page_host.rs` 在本任务开始前已有他人未提交修改，本报告未触碰。
- 计数口径：扫描 30 个文件、25,592 行（`chiron-ui` 核心 26 个文件 24,986 行 + `chiron-web` 2 个 Rust 源文件/HTML/构建脚本 606 行）。"自有环境变量"只统计本次范围内生产代码显式 `std::env`/`env!`/`option_env!`/`CARGO_*`；构建工具链本来就需要的标准变量单独注明。测试代码的 `include_str!` 与测试假数据不计为运行时配置。

## 0. 摘要

1. **核心 UI 与 Web 运行时代码不读取任何环境变量，也没有 `env!`/`option_env!`/`build.rs`。** `chiron-ui` 中唯一 `std::env` 出现在被排除的 `pages/media.rs:4657`（`temp_dir`），Web 端为 0。Web 构建脚本只引用 Cargo 标准变量 `CARGO_TARGET_DIR`（`scripts/build-wasm.ps1:59`）。所有版本相关的 Cargo 元数据、资产与跨文件字符串分别来自 Cargo 元数据、`include_bytes!`/`include_str!`、Rust 常量与构建参数。
2. **Web 的 API 地址是运行期同源推导，不是配置。** `window.location.origin()` → `ClientConfig::new`（只接受 http/https、拒绝 userinfo/query/fragment）→ `HttpChironClient`；origin 不可用或非法时退回无 client 的静态壳（`chiron-web/src/lib.rs:49-51,123-175`）。这满足"不引入 API 环境变量"，但生产上支持独立 API 域名或反向代理前缀时，目前没有合法的配置入口。
3. **桌面与 Web 的启动默认值、服务端默认值、UI 默认值不是同一条来源。** 启动 seed 固定 `ChironDark + ZhCn`（`chiron-web/src/lib.rs:32-35`、`chiron-desktop/src/main.rs:165,168`），client/gateway/store 默认也是 `chiron-dark + zh-CN`（`chiron-client/src/client.rs:49,59`、`chiron-gateway/src/preferences.rs:34,44`、`chiron-store/src/model.rs:46,50`），但 `chiron-ui` 自己声明 `Lang::DEFAULT = EnUs`（`i18n.rs:37`）且全仓无调用方。`ThemeName` 没有 `System` 变体，文档却说"跟随系统明暗"（`theme.rs:3`）。
4. **主题/语言只有 Settings 页面保存会落库。** 顶栏主题按钮和侧栏主题/语言按钮调用 `AppShell::toggle_theme`/`cycle_language`，只改本地状态，不调用 `save_preferences`（`shell.rs:271-294,436-443`；`sidebar.rs:125-128,1151-1168,1186-1201`）。只有隐藏预加载/正常打开的 `SettingsPage` 通过 `GET/PUT /v1/preferences` 持久化（`pages/settings.rs:100-129,735-752,843-847,883-912`）。用户从侧栏切换后，下次启动或偏好加载会被服务端值覆盖。
5. **UI 与协议的限额重复且文案写死数字。** `SESSION_TITLE_MAX_CHARS = 200` 在 UI 与 gateway 各一份，i18n 错误文案直接写"200"（`chat.rs:576`、`chiron-gateway/src/config.rs:442`、`i18n.rs:737,905`）；会话分页 `SESSION_PAGE_LIMIT = 100` 是服务端 1..=100 契约上限（`chat.rs:44,2433,2454`），Home 页另有自己的 100（页面审计范围）。UI 不应把这类协议不变量做成 DB 键；应移入 `chiron-contract` 并共享。
6. **没有外部服务/帮助/更新/CUA 链接，也没有默认模型/Provider 标签、轮询或自动重试间隔、feature flag。** 全核 grep 未发现 http(s) 业务 URL（只有 SVG `xmlns` 与 Markdown 测试示例）、GitHub/文档/更新/帮助/支持/CUA 入口；未发现默认模型名/Provider 名硬编码（Provider 列表来自网关 `/v1/models`，页面审计范围）；chat 只在用户点击后重试，无定时器/退避；没有 `cfg(feature)` 业务开关。这不是"已治理"，而是**这些入口尚未建立**：未来如果直接写字符串或加环境变量，会立刻违反本次目标。
7. **Web 部署层有 3 个固定安全头 + no-cache，但没有 CSP。** 静态响应设置 `Cache-Control: no-cache`、`X-Content-Type-Options: nosniff`、`Referrer-Policy: no-referrer`、`X-Frame-Options: DENY`（`chiron-cli/src/web.rs:177-185`）；无 `Content-Security-Policy`，也无 HSTS/Permissions-Policy。`web/index.html` 使用内联 `<style>` 与内联 module `<script>`（`index.html:11-56,62-99`），加 CSP 需要构建期 hash/nonce 或迁出内联，属于**必须构建期定、不能下放给用户配置**的安全策略。建议作为 P0 在开放生产 Web 前补齐。
8. **计数：**
   - 本次范围自有运行时环境变量 **0**；`env!`/`option_env!` **0**；`build.rs` **0**；构建脚本引用的标准环境变量 **1**（`CARGO_TARGET_DIR`）；`include_bytes!` **2**（两份 IBM Plex Sans）；`include_str!` **2**（测试用 `index.html` 与构建脚本）。
   - `chiron-web/src/config.rs` 跨文件字符串常量 **10**；Web 静态安全响应头：**3 个安全头 + Cache-Control**，CSP **0**。
   - 硬编码配置表 **27 项：P0 1 / P1 10 / P2 16**；另有 2 项表外架构/安全 P0（CSP、CUA/更新配置模型），合计 P0 **3**。
   - 重复/冲突 **11 组**（§4）；设计/结构保留常量：设计令牌与几何 `pub const` **258 个**（`tokens.rs` 123、`dsh_tokens.rs` 119、`dsh_theme.rs` 6、`theme.rs` 8、`components` 2），另有 **111** 个 DSH 语义色、**23** 个兼容色字段、**127** 个 i18n key（三语表 127/127/128，英文多 1 个测试探针）。
   - 当前 UI 核心中硬编码业务 URL **0**、轮询/退避间隔 **0**、feature flag **0**、默认模型/Provider 字符串 **0**、版本/关于/更新页面 **0**。

## 1. 范围、分层与现状

- 分层事实（与配置目标直接相关）：
  - `chiron-ui` 是纯 UI/状态机设计系统层，只接收 `(ThemeName, Lang, Option<Arc<dyn ChironClient>>)`；`AppShell::new(theme, lang)` 在 `shell.rs:215-249`，`with_client` 在 `257-263`。页面实体由 `PageHost` 懒创建；页面只拿到 client、主题、语言和 palette，不读取全局配置或环境变量。
  - `chiron-web` 只做平台入口、字体/资产、同源 client 构造与资产注入；`ShellSeed` 固定主题/语言。
  - 桌面入口自己读取配置文件/环境变量并构造 client（旁证：`chiron-desktop/src/config.rs`），**但 UI 层没有统一的运行时配置对象**，所以连接、更新、CUA 授权这类产品配置现在没有"可被 UI 消费"的载体。
  - `chiron-client` 拥有传输配置（超时、连接超时、响应上限、SSE 重连）；`chiron-gateway`/`chiron-store` 拥有偏好默认值与 wire 校验；`chiron-ui` 拥有 theme id、Lang tag、i18n 与设计 token。**同一条事实横跨 4 个 crate**，见 §4。
- `chiron-ui/src/shell/page_host.rs` 预加载隐藏的 `SettingsPage`：认证用户确定后（`preload_authenticated_pages`，162-170）创建 SettingsPage 只为触发 `get_preferences`，再用 `handle_settings_event`（823-837）把服务端确认值写回 shell 并同步到所有已创建页面。这是当前唯一的"用户偏好 → UI"链路。
- 现有 `SettingsPage` 明确只做 Appearance（theme）/Language/账户展示；文档写明 2FA、字体缩放、键盘快捷键、Provider/模型配置没有真实后端，不提供假开关（`pages/settings.rs:48-51`）。Preferences DTO 只有 `theme` 与 `language` 两个字段（`chiron-client/src/client.rs:118-138`），没有连接、更新、CUA、字号、密度等键。

## 2. 环境/构建注入清单

### 2.1 运行期环境变量（本次范围）

| 项 | 结论 | 证据 |
|---|---|---|
| `chiron-ui` 核心 | **0 个** `env!`/`option_env!`/`std::env` | 全目录 grep；唯一 `std::env::temp_dir` 在排除范围 `pages/media.rs:4657` |
| `chiron-web` | **0 个** | `chiron-web/src/**` grep 无匹配 |
| `build.rs` | **0 个** | `rust` 下无 `build.rs` |
| WASM 运行时 `std::env` | 不存在（wasm32-unknown-unknown 无进程环境）；API base 来自 `window.location.origin()` | `chiron-web/src/lib.rs:123-175` |
| 编译期 `env!` | 0（版本等元数据在本次范围没有用；CLI/engine/client 有 `env!("CARGO_PKG_VERSION")`，用于 User-Agent/`--version`，不在本层） | 旁证 `chiron-cli/src/health.rs:94`、`chiron-engine/src/config.rs:316`、`chiron-client/src/http.rs:85` |

### 2.2 构建期注入与构建输入

| # | 注入点/位置 | 当前值/行为 | 类型 | 评价/目标 |
|---:|---|---|---|---|
| 1 | `rust/Cargo.toml:17` + 各 crate `version.workspace = true` | workspace 版本 `0.1.0`；UI 当前不展示版本 | Cargo 元数据（编译期） | 保留为唯一版本来源；未来 V2.270101.1 或 About 展示由 `BuildInfo` 注入，不写字符串、不建配置键 |
| 2 | `rust/Cargo.toml:22`、`chiron-ui/Cargo.toml:12` | `gpui-kit = "=1.2.0"`，features `gpui-pre/component/assets`（desktop/web 各自使用） | 依赖锁定 | 保留；版本以 Cargo 为准，不在 UI 里写 "gpui-kit 1.0.0" 之类文案（Web 测试已禁止旧串） |
| 3 | `chiron-web/scripts/build-wasm.ps1:47`、`Cargo.lock` | 脚本 pin `wasm-bindgen 0.2.130`；crate 依赖写 `"0.2"`，lock 解析 0.2.130 | 构建工具版本 | 保留；建议加"脚本版本 == lock 版本"的 CI/单测，防止手工 pin 漂移 |
| 4 | `build-wasm.ps1:42,48,72-74` | target `wasm32-unknown-unknown`；`EnableWebThreads = false` 并显式抛错；不启用 gpui-kit `web-threads` | 构建不变量 | 保留为编译期不变量；不要变成用户/部署开关（会破坏 stable wasm 兼容） |
| 5 | `chiron-web/src/lib.rs:87-88`；`assets/fonts/OFL.txt` | `include_bytes!` 注入 IBM Plex Sans Regular/SemiBold；按 SIL OFL 分发 | 嵌入资产（编译期） | 保留离线自包含；不引入 CDN/字体 URL 配置 |
| 6 | `chiron-web/src/lib.rs:223-224`（测试） | `include_str!("../web/index.html")`、`include_str!("../scripts/build-wasm.ps1")` 用于同步守卫 | 测试注入 | 保留；是名称/标题/日志前缀跨文件一致的现有保障 |
| 7 | `chiron-web/src/config.rs:12-41` | 10 个跨文件常量：`APP_NAME/PAGE_TITLE/STATUS_ELEMENT_ID/WASM_BINDING_FILE/BUILD_OUTPUT_DIR_NAME/WASM_ARTIFACT_STEM/INDEX_PAGE_RELATIVE_PATH/WASM_TARGET/LOG_PREFIX/BOOT_LOG_MESSAGE` | 编译期跨文件契约 | 保留；可进一步从 Cargo 元数据派生 `WASM_ARTIFACT_STEM`/crate 名；不要做运行配置 |
| 8 | `chiron-web/src/lib.rs:49-51,123-175` | 页面 origin → `ClientConfig`；http/https、无 userinfo/query/fragment；失败退回静态壳并记录 warning | 运行期平台输入 | 保留同源默认；如产品需要独立 API 源，由部署配置显式给出并经过同一校验，不从 wasm env 读取 |
| 9 | `chiron-web/src/lib.rs:25-35,39-41,187`；`chiron-desktop/src/main.rs:165,168` | `SHELL_SEED = { ChironDark, ZhCn }`；`AppShell::new/with_client` 的构造参数由入口决定 | 入口注入（运行期） | 现状可工作但重复且与服务端默认脱节；改为统一默认常量/偏好加载（§4） |
| 10 | `chiron-web/src/lib.rs:94-100` | Web 显式 `CanvasFontFallback::EmojiAndCjk`（gpui-kit 默认 `Emoji`）；WebBackendPreference::Auto（WebGPU→WebGL2 回退） | 平台行为选择（编译期） | 保留；这是中文可读性/正确性要求，不做用户配置 |
| 11 | `chiron-cli/src/web.rs:177-185` | 静态响应：`Cache-Control: no-cache`、`X-Content-Type-Options: nosniff`、`Referrer-Policy: no-referrer`、`X-Frame-Options: DENY`；无 CSP | 部署安全策略（构建期固定） | 保留并补齐 CSP（见下）；不要下放为可配置项 |
| 12 | `build-wasm.ps1:28-31,59,78,92` | 参数 `-BuildProfile dev|release`；`CARGO_TARGET_DIR` 仅用于定位 target；调用 `cargo`/`wasm-bindgen` CLI | 构建参数 + 标准环境变量 | 保留；这是本次范围唯一读取的标准环境变量，不新增自定义环境变量 |

### 2.3 Web 安全头/CSP 建议（构建期固定）

- 现状：3 个安全头 + `Cache-Control: no-cache`（`chiron-cli/src/web.rs:177-185`）；**没有 CSP**。缓存策略为 `no-cache` 以避免入口 HTML 与旧 wasm/JS 混缓存（同文件 13-16 注释）。
- 需要纳入固定策略的内容：`index.html` 有内联 `<style>`（11-56）与内联 `<script type="module">`（62-99），并通过 `await import("./chiron_web.js")` 加载绑定；favicon 为 `data:,`；页面不读取远程字体/图片（字体由 wasm 内嵌字节注入），Markdown 图片也被替换为内联 1×1 PNG（`shell/chat_markdown.rs:30-33,159-162`）。因此合理基线是：`default-src 'self'; script-src 'self' 'wasm-unsafe-eval' <内联脚本 hash/nonce>; style-src 'self' <内联样式 hash/nonce>; connect-src 'self'; img-src 'self' data:; font-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'`（具体指令集由 Web 平台实际资源和反向代理头决定；`frame-ancestors` 与 `X-Frame-Options: DENY` 双保险）。不要用 `script-src 'unsafe-inline'` 长期换方便；应把内联脚本/样式外置，或在构建时生成 hash/nonce。
- 这些头必须由构建产物/网关静态服务统一输出，不能由用户偏好、数据库或环境变量覆盖；如反代另设 CSP，需与仓库策略做一致性检查。CSP 无 CSP 属安全缺口，列为 P0 #2。
- 同源/协议不变量：`frame-ancestors 'none'` 对应桌面内嵌 WebView 场景要单独评估，但当前 `X-Frame-Options: DENY` 已是既有决策；本报告不建议在 UI 配置里开放"允许被嵌入"。

### 2.4 环境变量最小化建议

1. **默认路径零自定义环境变量。** 本次范围已经是 0；保持。构建只需要 `CARGO_TARGET_DIR`（可选）、`PATH`/`CARGO_HOME`/toolchain 这些 Cargo 标准变量。不要把 `CHIRON_WEB_API_BASE`、`CHIRON_WEB_TITLE`、`CHIRON_UI_*` 加进 wasm 构建或运行时。
2. **版本来自 Cargo，不来自环境。** UI 若不展示版本就保持现状；未来 About/更新比较由构建脚本把 `CARGO_PKG_VERSION`（+ 可选 commit/构建时间）编译进 `BuildInfo`，服务端 `/v1/version` 或更新清单给出可比较的产品版本（如 V2.270101.1）。禁止 `CHIRON_UI_VERSION` 之类运行时覆盖。
3. **连接地址来自宿主部署配置，不来自 UI env。** Web 默认同源；如产品需要独立 API 域名，应由同一台 Web 服务器在构建/部署时生成 HTML/JSON 注入（或由反向代理保持同源），并沿用 `ClientConfig` 校验。桌面由已有配置文件/启动参数解析后注入 `AppShell`，不要让 UI 直接读 `std::env`（旁证：桌面 `main.rs` 目前并未消费 `config.api_base_url`，见 §4）。
4. **URL/更新/帮助/CUA 入口来自服务端产品信息或部署配置。** 编译期只保留品牌默认（如官方文档地址）与协议/安全不变量（scheme allowlist、签名公钥、下载源 allowlist）。自托管部署需要的帮助/支持地址由部署侧 `product_info` 覆盖；不要为每个链接发明环境变量。
5. **feature flag 走服务端 capabilities。** 当前 UI 无 feature flag。未来页面显隐、更新开关、CUA 能力只能来自服务端能力清单/部署策略；客户端不读 env，也不接受客户端单方面开启高风险能力。
6. **构建工具版本用依赖锁定 + 校验。** `wasm-bindgen` 已在脚本中 pin，建议用 CI 从 `Cargo.lock` 核对；不需要环境变量。
7. **本报告范围外但相邻的环境变量。** `chiron-desktop` 另有 `CHIRON_CONFIG_PATH`、`CHIRON_DATA_DIR`、`CHIRON_API_BASE_URL`、`CHIRON_REQUEST_TIMEOUT_SECS`（`chiron-desktop/src/config.rs:15-18`）；其中 `CHIRON_API_BASE_URL` 被 `Config::apply_env` 读取但 `main.rs` 生产路径未消费（`main.rs:136-137,187-219` 只用 `request_timeout_secs` 和嵌入网关）。这属于桌面审计，但与"最小化环境变量/连接配置"直接相关，建议由主任务合并处理。

## 3. 硬编码配置表

说明：本表只列"可成为运行/产品配置"或"与配置来源有关"的项；纯设计尺寸/颜色/字号不在此表，见 §5。优先级 P0 = 生产开放前必须解决；P1 = 应在生产版前统一/收敛；P2 = 说明与整理即可，不建议为它增加 DB 键、环境变量或后台开关。表内计数：27 项（P0 1 / P1 10 / P2 16）。

### 3.1 产品、品牌、版本、默认偏好

| # | 文件:行 / 当前值 | 目标来源或键 | 优先级 | 备注 |
|---|---|---|---|---|
| A1 | `i18n.rs:609,757,936`、`chiron-web/src/config.rs:12`、`chiron-desktop/src/config.rs:12`（App 名均 "Chiron"）；`shell/sidebar.rs:223`（logo 字母 "C"） | 编译期单一 `BrandInfo.product_name`（品牌不翻译，i18n 表仍可保留 `app.name` 但取值来自同一常量）；Web/桌面/侧栏引用它；**不建** DB 键 | P1 | 改名要改 5+ 处；i18n 测试只断言品牌是唯一未翻译项，不保证跨 crate 一致 |
| A2 | `chiron-web/src/config.rs:15` 的 "Chiron Web"；`web/index.html:10` `<title>Chiron Web</title>`；`chiron-web/src/lib.rs:112-119` 窗口标题 | 编译期 `BrandInfo.web_title`；HTML `<title>` 由构建模板从同一值生成或被测试对齐 | P2 | 现有测试已检查标题一致；加载页为静态 |
| A3 | `rust/Cargo.toml:17`（`version = "0.1.0"`）；UI 无版本/关于文案；未来 V2.270101.1 无注入点 | 编译期 `BuildInfo { version, commit? }`（`CARGO_PKG_VERSION` 来自 Cargo）；About 从它渲染；更新比较由服务端清单/客户端 BuildInfo 完成；**不是**运行配置 | P1 | 不要在源码写 `0.1.0`/`V2.270101.1`；当前没有 About/版本 UI，建立入口时按此设计 |
| A4 | `chiron-web/src/lib.rs:32-35` 与 `chiron-desktop/src/main.rs:165,168` 均固定 `ChironDark + ZhCn`；client/gateway/store 默认同为 dark/zh-CN | 单一默认常量（放在 `chiron-contract`/`chiron-client`，UI 种子/测试引用）；用户级覆盖仍走 `/v1/preferences` | P1 | 改默认值需多点同步；目前方向一致但无跨 crate 断言 |
| A5 | `i18n.rs:37`：`Lang::DEFAULT = EnUs`，grep 全 `rust/crates` 无调用 | 删除该常量（或改为与服务端 `DEFAULT_LANGUAGE` 一致的常量由一个来源导出）；调用方不需要"未指定语言"时默认 EnUs | P1 | 唯一 UI 侧默认语言却是英文，和 seed/服务端 zh-CN 相反；属于潜伏漂移 |
| A6 | `theme.rs:3` 注释"跟随系统明暗"，`theme.rs:57-62` 只有 `ChironLight`/`ChironDark`，无 System；启动固定 Dark | 若产品要跟随系统：在**偏好层**增加 `ThemePreference { Light, Dark, System }`，解析后再选中 `ThemeName`；`ThemeName` 保持 2 个具体主题 | P2 | 当前文档/行为不一致；不要给 `ThemeName` 加 `System` 以免 wire 值/预设表漂移 |
| A7 | `theme.rs:123-133`：9 个 `GPUI_KIT_THEME_FAMILIES`（Catppuccin…GitHub）硬编码占位，不参与解析 | 若设置页要展示 gpui-kit 家族，读 gpui-kit 真实主题注册表；否则删除该常量 | P2 | 死配置/误导性"可切换"占位；不接后台 |
| A8 | `shell/pages.rs:567-611`（无 client 的静态 Settings，仅本地 theme/lang） vs `pages/settings.rs`（有 client 的 SettingsPage，走 `/v1/preferences`） | 单一 Settings 视图；静态/离线时不提供假保存，显示"未连接"或禁用 | P1 | 两套 UI 与语义；无 client 时切换不持久化 |
| A9 | 全核未发现 docs/GitHub/update/help/support/CUA 链接或入口（只有 SVG 命名空间与 Markdown 测试样例） | 生产由服务端 `product_info`/部署配置下发链接目录；编译期保留品牌默认与 scheme allowlist；**不要**在组件/HTML 里新写 URL | P1 | 现在没有可移除的硬编码 URL；这是"未来入口"设计，Web 端不得用环境变量注入 |

### 3.2 连接、传输、限额、展示

| # | 文件:行 / 当前值 | 目标来源或键 | 优先级 | 备注 |
|---|---|---|---|---|
| B1 | `chiron-web/src/lib.rs:49-51,123-175`：API base = `window.location.origin()`；无效则静态壳；无独立 API 源入口 | 部署配置 `ui.connection.api_base`（Web 默认同源；只允许 http/https、拒绝 userinfo/query/fragment）；宿主解析成 `ClientConfig` 传给 `AppShell`；Settings 只读展示"生效地址" | **P0** | 生产远程/团队网关、反代前缀目前只能改代码；连接变更需重建 client/重新认证；不得在 URL/存储泄露 token（现状无 token in URL） |
| B2 | `chiron-client/src/config.rs:10-16`（UI 透传使用）：请求 30s、连接 10s、响应上限 8 MiB、SSE 重连 500ms；UI 无配置入口 | 部署配置 `ui.connection.request_timeout_ms/connect_timeout_ms/max_response_bytes/sse_reconnect_ms`，由宿主构造 `ClientConfig`；UI 只读展示 | P1 | 归 `chiron-client` 所有；不要在 UI 复制默认值；变更后重建 transport |
| B3 | `chat.rs:44,2433,2454`：`SESSION_PAGE_LIMIT = 100`；服务端契约 1..=100；Home 页另有 100（页面范围） | 协议常量移入 `chiron-contract`（如 `SESSION_LIST_MAX_LIMIT=100`），UI 引用；UI 默认页大小独立；有分页后才考虑做成用户偏好 | P1 | 大于 100 会被网关 400；按现有"只拉第一页"语义，调小只会少显示，无收益 |
| B4 | `chat.rs:576`：`SESSION_TITLE_MAX_CHARS = 200`（注释称与 gateway 一致）；`i18n.rs:737,905` 文案写死 200 | 协议常量 `SESSION_TITLE_MAX_CHARS` 移入 `chiron-contract`；UI 本地校验引用；i18n 文案改 `{max}` 占位符渲染；服务端仍是最终裁决 | P1 | gateway `config.rs:442` 有独立副本；UI 与文案可能同时漂移 |
| B5 | `chat.rs:2621-2633`：会话时间固定 `YYYY-MM-DD HH:MM UTC` | 默认 UTC；若要区域化，作为用户偏好/区域设置（格式、时区），由 UI 格式化层统一；至少应由 i18n 控制 | P2 | 切语言不会改变时间格式；与主题/语言同属"用户偏好"但后端 DTO 目前没有该键 |
| B6 | `chat.rs:2604-2618` 名称回退 `name→nickname→username→email→id`（全空返回 `""`）；`sidebar.rs:1004-1009` 空时显示 `"—"`；`pages/profile.rs:1171,1424` 显示本地化"未命名用户" | 单一 `display_name(user)` 辅助（contract/ui）；空值由 i18n 提供同一本地化回退；侧栏/Profile/Chat 共用 | P2 | 三处回退语义不同；contract 注释（`dto.rs:69`）称缺省回退邮箱，实际顺序还含 username/id |

### 3.3 导航、交互与布局行为

| # | 文件:行 / 当前值 | 目标来源或键 | 优先级 | 备注 |
|---|---|---|---|---|
| C1 | `shell.rs:41-58,222`（16 项 `NAV_ITEMS`、默认 Home）；`shell/layout.rs:22-54`（3 组 `NAV_GROUPS`、图标映射）；`shell/pages.rs:38-99`（页面分派）；`page_host.rs:53-74`（15 个页面槽位 + login） | **保留编译期结构**。如果生产要按租户/授权隐藏页面，消费服务端 capabilities 过滤显示；页面注册表/默认顺序仍编译期 | P2 | 增页需同步 4 处（有测试守 NAV_GROUPS 覆盖）；不要为每页建 DB 键 |
| C2 | `shell.rs:68-71`：`ctrl-k`/`ctrl-shift-p`；`sidebar.rs:119` 提示 `"Ctrl K"`；`shell/pages.rs:834,882-883` 提示 `"Enter"`/`"Esc"` | 保留绑定；提示从同一快捷键定义派生（并处理 macOS 的 Cmd 变体）；若未来开放自定义快捷键，需偏好 + 生效层，而非改这几个字符串 | P2 | 提示文字与真实绑定可不同步；当前没有快捷键设置后端（Settings 文档亦明确） |
| C3 | `shell/pages.rs:26,746,772,785-786`：命令面板宽 560、结果区 `max_h 360`、顶部 64、`max_w 92%` | 保留设计/布局常量；若要可调，走 UI density/zoom 偏好，而非单独 DB 键 | P2 | 纯视觉 |
| C4 | `shell.rs:241`：初始 `viewport_width = 1440.0`（首帧前/无窗口测试用，渲染即被真实窗口宽度覆盖） | 保留布局默认值 | P2 | 不是产品配置 |
| C5 | `shell.rs:567`：审批编辑 `auto_grow(3,12)`；`shell.rs:1072`：聊天输入 `auto_grow(1,6)` | 保留交互常量；若支持字号缩放，行数上限应按偏好计算 | P2 | 当前无字号设置；不要拆成独立配置 |
| C6 | `shell/pages.rs:284`：Home 最近会话 `take(3)` | 保留展示常量；若产品要可调，放用户显示偏好 | P2 | 纯展示 |
| C7 | `shell.rs:271-294,436-443`；`sidebar.rs:125-128,1151-1168,1186-1201`：顶栏/侧栏切换 theme/lang 仅改本地状态，不调用 `save_preferences`；只有 SettingsPage 保存 | 所有偏好入口统一走 `PreferencesService`（读/写/确认/错误回滚）；未认证或离线时明确"未保存"或禁用；加载后以服务端确认值同步 | **P1** | 用户可见问题：侧栏切换后重启/下次偏好加载被覆盖；与 A8 同根因 |
| C8 | `shell/pages.rs:437-538` 的主题/语言选项与 `pages/settings.rs` 重复实现 | 单一设置组件和数据源；静态壳复用 `SettingsPage(client=None)` | P2 | 去重后 A8/C7 的系统行为自然统一 |

### 3.4 组件默认文案/尺寸

| # | 文件:行 / 当前值 | 目标来源或键 | 优先级 | 备注 |
|---|---|---|---|---|
| D1 | `components/code_block.rs:125`：默认 `copy_label: "Copy"` | 默认值不再硬编码英文：要么必填，要么由 `i18n::tr(lang, Msg::Copy)` 提供；现有调用方已多传 `tr(Msg::Copy)`（如 `chat_view.rs:688,708`） | P2 | 未传 label 的调用会出现未本地化英文；不涉及后台配置 |
| D2 | `components/modal.rs:159`：默认 `close_label: "Close"` | 同 D1，用 `Msg::Close` 或调用方必填 | P2 | 同上 |
| D3 | `components/menu.rs:34,76-77,88,145`（min_w 144、max_w 360、max_h 480、项高 34）；`modal.rs:101`（380）；`tooltip.rs:68`（360）；`input.rs:341`（72）；`code_block.rs:33`（320）与 `shell/chat_view.rs:689,709`（工具 240） | **保留设计 token/组件默认**；不建 DB 键；字号缩放时按 §5 的机制在消费点应用乘数 | P2 | 列此只为防止被误迁到后台配置；当前没有字号/密度偏好 |
| D4 | `icons.rs:365`：图标默认 16px | 保留 | P2 | 组件几何 |

## 4. 重复与冲突（11 组）

| # | 主题 | 副本 / 证据 | 风险 | 建议 |
|---:|---|---|---|---|
| R1 | 默认主题/语言来源 | `Lang::DEFAULT=EnUs`（`i18n.rs:37`，无调用）；client `DEFAULT_THEME/DEFAULT_LANGUAGE`（`client.rs:49,59`）；gateway `preferences.rs:28-44`；store `model.rs:46,50`；Web seed（`lib.rs:32-35`）；desktop seed（`main.rs:165,168`） | 默认值多点修改、方向不一致；UI 侧常量是英文而实际全链路 zh-CN | 统一 canonical 常量并让 UI/入口引用；删除无调用默认；加跨 crate 等式测试（目前只有 client==gateway==store，`chiron-client/tests/preferences_rename.rs:108-111`） |
| R2 | 主题 id / 语言 tag（wire） | `ThemeName::id`（`theme.rs:69-73`）、`Lang::tag`（`i18n.rs:40-45`） vs `chiron-client/src/client.rs:43-57` vs `gateway/src/preferences.rs:28-44` vs `store/src/model.rs:46-50` | 任一侧改字符串会导致偏好 PUT 400/不可读；UI 不在现有跨 crate 断言内 | 将 wire 值收进 `chiron-contract`（或 client 导出），UI/gateway/store 引用；Settings 往返测试保留 |
| R3 | 品牌名 | i18n 三表均 "Chiron"（`i18n.rs:609,757,936`）；`chiron-web/config.rs:12`；`chiron-desktop/config.rs:12`；侧栏 logo "C"（`sidebar.rs:223`） | 改名/白标要逐处同步，HTML 标题、日志前缀、窗口标题易遗漏 | 单一 `BrandInfo` 编译期常量（不翻译）；品牌变化是发版行为，不做后台/环境配置 |
| R4 | Web 标题 | `chiron-web/config.rs:15` 与 `web/index.html:10`；窗口标题 `lib.rs:112-119` | 已用测试 `index_page_matches_runtime_configuration` 守卫；新增产物（如 PWA manifest）仍可能漏 | 继续测试守卫；新文件从同一模板/常量生成 |
| R5 | 版本/构建信息 | `rust/Cargo.toml:17`（0.1.0）；CLI/engine/client 的 User-Agent/`--version` 走 `env!("CARGO_PKG_VERSION")`（旁证）；UI/Web 无版本进入构建产物 | 将来 About/更新/诊断各自硬编码版本，UI 与服务端版本不可比 | 建 `BuildInfo` 单一编译期对象；服务端产品版本 vs 组件版本分开命名（如 V2.270101.1 vs crate 0.1.0） |
| R6 | 会话标题上限 200 | UI `chat.rs:576`；gateway `config.rs:442`；测试硬编码 `"t".repeat(200)`（`chiron-client/tests/preferences_rename.rs:542`）；i18n 文案写 200（`i18n.rs:737,905`） | 校验、协议、文案三处漂移；改上限会漏文案 | 协议常量入 contract；i18n 占位符；保留 gateway 最终裁决 |
| R7 | 会话分页上限 100 | UI `chat.rs:44`；网关校验 `router.rs:1128`（1..=100）；首页自己的 100（页面范围）；多个列表 API 都是 1..=100 | UI 调大→400；不同页面各自复制，无统一常量 | 共享协议常量；页面列出各自默认值，不做 DB 键；如需单位置配置，只在服务端策略里下发上限 |
| R8 | 默认/空用户显示名 | `chat.rs:2604-2618` 空串；`sidebar.rs:1004-1009` "—"；`profile.rs:1171,1424` 本地化"未命名用户"；contract 注释 `dto.rs:69` | 同一用户在 shell/sidebar/profile 显示不同，且 i18n 未统一 | 收一个 helper，空值本地化；contract 注释与实现对齐 |
| R9 | 连接基础地址模型 | Web：`location.origin()`（`chiron-web/src/lib.rs:49-51`）；桌面：`main.rs` 用嵌入网关随机回环/`connect_embedded_gateway`（137,187-219），而 `chiron-desktop/src/config.rs:17-21,34-48` 的 `api_base_url`/`CHIRON_API_BASE_URL` 在 main 中无消费；默认值 `127.0.0.1:8000` 是另一套 | 两套模型、一个未生效的配置项；运维以为设置了 API 地址但实际走嵌入网关；生产远程模式无法配置 | 统一"解析后的连接配置"；桌面明确默认嵌入/可选外部；Web 默认同源+显式部署覆盖；由桌面审计清理未消费 env（B1 的旁证） |
| R10 | 主题/语言编辑入口与持久化 | 顶栏/侧栏直接改本地（`sidebar.rs:125-128,1151-1168,1186-1201`；`shell.rs:271-294,436-443`）；静态 Settings（`shell/pages.rs:567-611`）；`SettingsPage`（`pages/settings.rs`）写 `/v1/preferences`；`PageHost` 隐藏预加载（`page_host.rs:162-170,823-837`） | 用户从不同入口改同一偏好得到不同持久性；隐藏页的 `PreferencesLoaded` 会覆盖本地切换 | 单一写入通道；PageHost 负责读/写/同步；侧栏按钮调用同一个保存动作；覆盖测试（目前 shell 测试只验证本地状态） |
| R11 | 页面注册表 | `NAV_ITEMS`（`shell.rs:41-58`）、`NAV_GROUPS`（`layout.rs:22-54`）、`main_area` 分派（`pages.rs:37-100`）、`PageHost` 槽位与 `ensure_active_page`（`page_host.rs:53-74,114-158`）、各页 `nav_icon` | 新增/隐藏页要改 4-5 处；目前的测试只守导航项分区覆盖，不守 main_area/PageHost 对应 | 用单一页面描述表驱动（id、Msg、icon、slots），测试枚举完整性；运行期只加能力过滤，不加可配置布局 |

补充（不是重复但相关）：i18n 三语表 127/127/128（英文多 `FALLBACK_PROBE_KEY`，`i18n.rs:604,932`），测试显式断言 127（`i18n.rs:1185`）；品牌是唯一未翻译项（测试名 `only_the_brand_name_is_untranslated`，`i18n.rs:1256`）。页面各自的 Copy/Text 表不在 `i18n.rs` 内（页面审计范围），所以 127 只是核心表契约，不能代表全应用文案 key 数。若未来把页面文案并入核心表，需要同步更新此断言而不是绕过。

## 5. 保留常量（设计/结构）及理由

### 5.1 设计系统（保留编译期）

| 类别 | 位置/数量 | 理由与机制 |
|---|---|---|
| 旧令牌（兼容 API） | `tokens.rs` 123 个 `pub const`：36 个 `COLOR_*` + `COLOR_PALETTE`、13 档间距（243-267）、8 档圆角（279-293）、9 档字号（311-329）与 4 档行高（346-354）、5 个动效时长 + 4 条曲线（366-391）、11 个 z-index（411-431）、5 个断点（451-463）、侧栏/控件/图标尺寸（472-496） | 公共契约、跨桌面/wasm 共享；已有守卫测试（唯一性、顺序、对比度等）。不迁移到 DB；调主题是选择预设集，不是逐值配置。旧值与 DSH 值不同是已知迁移取舍（`dsh_tokens.rs:26-30`），不要为了"统一"改旧值。 |
| DSH 令牌 | `dsh_tokens.rs` 119 个 `pub const`：`DSH_REFERENCE_COMMIT="c66d0951"`（41）、静态色阶（47-155）、27 个排版角色（189-259）、圆角/间距/动效/缓动（294-409）、阴影/elevation（458-508）、布局尺寸（521-611） | 设计来源的静态转录，不是运行时同步（`dsh_tokens.rs:1-24`）。`DSH_REFERENCE_COMMIT` 是溯源证据，保留为常量；不要做成可配置/自动拉取。布局常量（侧栏 280/264/420/56、自动折叠 1024、内容列 680/0.64/880、composer 912、用户气泡比例等）已有纯函数测试（`shell/layout.rs`）。 |
| 主题色板 | `dsh_theme.rs`：`DSH_LIGHT`/`DSH_DARK` 两套完整语义色（598-876），`DSH_PALETTE_COLOR_COUNT=111`（369）；`theme.rs` 23 字段兼容映射（52,246-288） | 主题切换是整包替换 `DshTheme`/`DshPalette`（`dsh_theme_for`，`dsh_theme.rs:886`），通过偏好里的 `chiron-light`/`chiron-dark` 选择；用户不逐色编辑。新增主题应作为**预设集**（编译期或受控资源），并满足对比度/AA 测试；不要给每个颜色建 DB 键。 |
| 兼容主题元数据 | `theme.rs`：`ThemeName::ALL`/id/display_name（57-100）；`GPUI_KIT_THEME_FAMILIES`（123-133） | `id` 用于持久化/wire，`display_name` 目前未本地化（"Chiron Light/Dark"，注释说明后续由 i18n 提供）；若本地化，新增 i18n key，保留 wire id 不变。`GPUI_KIT_THEME_FAMILIES` 是未消费占位（A7），建议删除或换成真实注册表。 |
| 组件几何/状态默认 | `components` 2 个 `pub const` + 各 `*_style()` 默认：菜单 144/360/480、项高 34、badge 发丝线、button 28/36、modal 380、tooltip 360、input 高 32、textarea min 72、代码块 320/240、focus ring 2、圆角/字重等 | 设计尺寸，不是运行时产品配置；已有样式测试（菜单/模态/按钮/badge/代码块/输入）。只在出现"字号/密度"偏好时，在消费点用统一增量/乘数（见下），而不是把每像素变成配置。 |

### 5.2 安全 / 协议 / 品牌 / 稳定结构（必须编译期，不能后台可调）

- **Markdown 安全不变量**：`MARKDOWN_RAW_HTML=false`（`shell/chat_markdown.rs:30`）；所有图片替换为内联 1×1 透明 PNG（33,159-162）；`safe_markdown_url` 只接受 `http`/`https`，拒绝其他 scheme、相对路径、空白/控制字符（48-64），渲染与点击都校验（162-167）。这是 XSS/外链泄露边界，绝不能变成偏好/环境配置。
- **同源与连接校验**：`ClientConfig::new` 只接受 http/https、拒绝 userinfo/query/fragment（`chiron-client/src/config.rs:18-47`）；浏览器不使用 URL/本地存储保存 token（`chiron-web/src/lib.rs:131-135` 注释与实现）。即使将来允许独立 API 源，也必须保留这些校验；不能让用户填任意带凭据的 URL。
- **Web 加载与 framing 策略**：`X-Frame-Options: DENY`、`nosniff`、`no-referrer`、`Cache-Control: no-cache`；CSP 建后同样固定（§2.3）。`index.html` 的静态 `lang="zh-CN"`/`color-scheme: dark`（2,6）与种子默认对齐；它只用于 wasm 启动前，不可能在启动前知道服务器偏好；保留为"默认种子"的镜像并加测试即可，不要做预启动偏好注入。
- **协议常量**：消息角色 `user/assistant/tool/system` → i18n（`chat.rs:2593-2600`）；审批 `approve/reject/edit`（`136-145`）；SSE 事件字段 `text/thinking/tool_call/approval/tool_result`（模块文档 11-30 与解析代码）；主题/语言 wire 值（R2）；会话标题 200、分页 1..=100（R6/R7）；把重复的数值/字符串移入 `chiron-contract` 共享，但仍为编译期/协议常量，不作为后台键。
- **品牌**：产品名/字标（"Chiron"、侧栏 "C"、Web 标题）是品牌资产，按用户目标保留编译期；建议聚合为 `BrandInfo`，但不要做后台可改（否则等于白标/数据库改品牌，超出本次目标且涉及签名/缓存/标题一致性问题）。
- **稳定 UI 结构**：16 页导航与 3 个分组、`Msg`/`IconKind` 映射、默认 Home、登录后 Chat（`page_host.rs:782`）、`NAV_ITEMS` 顺序、快捷键 `ctrl-k`/`ctrl-shift-p`、命令面板排序/选择循环、元素/无障碍 id、`__chiron_shell_focus:` 前缀（`shell.rs`/`sidebar.rs` 多处）、主题/语言列表顺序。这些是测试与可访问性/自动化契约，保留编译期；只允许在服务端 capabilities 层面过滤**可见性**，不动态改顺序/id。Automation/e2e 依赖这些稳定 id，不要当"配置"。
- **i18n 表**：127 个 key 与三语值是编译期资源；语言偏好只选择表（`tr`/`tr_key`），缺 key 回退 `zh?` 实际是英文表再回退 key（`i18n.rs:1112-1125`）。如果将来换远程文案，保留 key 枚举与回退规则，另加版本化 bundle；不要把核心 key 的自由文本放开成用户可改。
- **字体**：IBM Plex Sans 随 Web 内嵌（OFL），不引入 CDN；品牌/正文默认字体族由 gpui-kit + 嵌入字体决定，`CanvasFontFallback::EmojiAndCjk` 是正确性要求。字体族选择若将来开放，应以"主题/排版偏好"方式（预置组合）而非任意 URL。

### 5.3 若被主题/语言/偏好控制，具体机制

| 用户可调项 | 现有机制 | 应保留的边界 |
|---|---|---|
| 主题（明暗） | 偏好 `theme` 字符串 → `ThemeName::from_id` → `dsh_theme_for`/`theme_for`；`SettingsPage` 通过 `save_preferences` 保存；`PageHost` 收到确认事件后 `set_theme` 并 `sync_page_theme_lang` 通知所有已创建页面（`page_host.rs:454-663,823-837`） | 只允许 `ThemeName::ALL` 的已知 id；UI 接受服务端确认值，不接受任意主题名；不要为单色/单尺寸建 key。侧栏/顶栏按钮必须走同一保存链路（C7）。 |
| 语言 | 偏好 `language` → `Lang::from_tag`/`SettingsValues::from_preferences` 校验 → `set_lang`；`Lang::is_rtl` 只对 `ar` 为真 → `sync_layout_direction` 设置全局布局方向（`shell.rs:76-83`） | 语言标签/三语表是编译期集合；`Lang::Ar` 的 RTL 是布局不变量；新语言需同时提供三语表完整性测试，不能只接受服务端字符串。 |
| 字号/密度（尚未实现） | Settings 文档明确无字体缩放后端（`pages/settings.rs:48-51`）；`dsh_tokens.rs:162-166` 说明 DSH 字号设置是对正文/Markdown 阶梯整体平移，GPUI 可记录基准、由调用方应用相同像素增量 | 若实现：偏好存一个增量/档位（如 `content_font_delta_px`），在 `apply_type`/token 消费处统一应用；不要逐组件存像素值，也不要改 `DSH_TYPE_*` 的编译期基准。 |
| 侧栏宽度/折叠 | 当前只有折叠 + `<1024` 自动折叠，`sidebar_collapsed_override` 存在 `AppShell` 内存（`shell.rs:179,387-405`），不持久化；`DSH_SIDEBAR_MIN/MAX_WIDTH` 已存在但未接拖拽（`dsh_tokens.rs:521-531`） | 若做可拖拽宽度：偏好存宽度（clamp 到 264..420，断点 1024 仍固定），可用 `DSH_SIDEBAR_*`；不要在 UI 里硬编码新的宽度档。当前未实现，不要提前加 DB 键。 |
| 文案 | 偏好 `language` 选表；`Msg` 枚举是编译期 API | 新增 key 要过三语非空/唯一/127 计数测试；页面自有文案表未并入（页面审计）；品牌 `app.name` 保持不翻译。 |
| 连接/更新/CUA（未实现，见 §6） | 无现有偏好键；Preferences DTO 只有 theme/language | 不能塞进现有 theme/language 之外的自由字段而不升级 DTO/契约；按"部署策略 vs 用户偏好"分层，见 §6。 |

## 6. UI 配置消费建议（只设计、不实现）

### 6.1 配置边界：三种来源，不要混成一个"设置"

1. **编译期不变量**（构建时确定，运行期只读）：版本/品牌、设计 token、协议常量、安全策略（Markdown/同源/CSP/frame）、页面与 i18n 结构。来源：源码/Cargo/构建注入。**禁止**后台/环境变量覆盖。
2. **部署/运行时配置**（管理员或宿主确定，UI 只读展示）：API base、传输超时/上限/SSE 重连、更新通道与 feed、更新公钥/签名策略、CUA 能力与授权策略、自托管帮助/支持 URL、功能能力清单。来源：桌面 config 文件/启动参数、Web 服务端注入的版本化 JSON（不要 wasm env）。需要明确"仅管理员可见/可改"，UI 支持只读展示与诊断。
3. **用户偏好**（用户可改，服务端按用户+租户保存）：theme、language（现有）；未来可选字号增量、密度、时区/时间格式、侧栏宽度；CUA 的**逐次用户同意**属于用户行为，不是持久配置（授权策略本身是部署/租户策略）。来源：existing `/v1/preferences` 或升级后的偏好 API。

优先级：安全/协议不变量 > 部署策略 > 用户偏好 > 编译期默认。服务端必须做最终校验；UI 的显示/禁用只是 UX。

### 6.2 现有 Settings / PageHost 接入点（事实清单）

- `SettingsPage`（`pages/settings.rs:735-909`）：`SettingsEvent::{PreferencesLoaded, PreferencesSaved, AuthRequired}`；创建时若 client 存在即 `get_preferences`，加载/保存成功才应用服务端返回 DTO；失败保留旧值并给可读错误（400/401/403/413/5xx/网络）；无 client 只显示错误、不假保存。`SettingsValues` 只接受 `chiron-light|chiron-dark` + `zh-CN|en-US|ar`（159-164）。
- `PageHost`：`preload_authenticated_pages` 在认证后创建隐藏 Settings 以拉偏好（162-170）；`handle_settings_event` 写回 shell 并 `sync_page_theme_lang`（823-837）；`sync_page_theme_lang` 对每个已创建页面分别调用 `set_theme`/`set_lang`/`set_palette`/`set_theme_name` 等不同签名（454-663）；`mark_authenticated` 清空页面后选 Chat 并重新 hydration（769-787）。**任何新配置若要影响所有页面，必须在这里有明确的同步路径，而不是只在某个页面内生效。**
- `AppShell::new/with_client`：唯一外部注入点是 `(ThemeName, Lang, Option<Arc<dyn ChironClient>>)`；没有 `Config` 参数。`client()`（362-364）向页面复用同一个 `Arc`。连接配置在进入 UI 前已固化在 `ClientConfig`（`chiron-web/src/lib.rs:49-51,147-158`；桌面 `main.rs:136-137` 经 `connect_embedded_gateway`）。
- 页面侧只接收主题/语言/palette/client（`PageHost::create_*`，172-427；`Room` 见各页构造函数）。Models 页另有 Provider 管理后端（页面审计范围；provider API 真实存在），Provider 列表/凭据信息不经过 UI 配置表。
- 目前没有"配置服务/配置 DTO"：无 `GET /v1/config`、`/v1/capabilities`、`/v1/version` 等（`chiron-client` 路由与 gateway router 均未发现；Preferences 仅两项）。也没有共享的 `SettingsRegistry`；UI 配置只能靠构造参数 + client 调用。生产要加"连接/更新/CUA"时，这是必须新增的契约层。
- 偏好读取的容错语义值得注意：`chiron-client/src/protocol.rs:1810-1837` 解析 Preferences 时对缺失/未知 wire 值替换为默认值；而 `SettingsValues::from_preferences`（`pages/settings.rs:159-164`）对未知值返回 `None` 并保留旧值。**部署配置**（连接/更新/CUA）不要复制"未知值静默默认"的做法：未知/校验失败应明确报错并拒绝高风险能力（失败关闭），用户外观偏好才可回退默认。现有 DTO 无 schema 版本。

### 6.3 生产版 UI 配置入口设计

建议新增一个由**宿主解析一次**的 `UiRuntimeConfig`（只设计）：

```
UiRuntimeConfig {
  build: BuildInfo,                 // 编译期：version/commit（只读）
  connection: ConnectionConfig,     // api_base + 传输限制（不含任何 secret/token）
  update: UpdatePolicy,             // channel/feed/公钥/检查间隔/自动下载策略
  cua: CuaPolicy,                   // 能力、授权范围、超时、审计/同意要求
  product_info: ProductInfo,        // 帮助/文档/支持/版本说明链接（可被部署覆盖）
  capabilities: FeatureSet,         // 页面/功能可见性（只减不增或向后兼容）
}
```

- 由桌面启动配置/Web 构建注入解析后传给 `AppShell`（或 `AppShell::with_runtime_config`）；不要由 `chiron-ui` 直接读文件/env。所有字段带 schema 版本（如 `ui.runtime.v1`）和来源标签（build/deployment/user），UI 的 Settings 可显示"生效值/来源/是否只读"。
- 分节建议（Settings 页面内 tabs 或分组，而非把内容硬编码进当前 Appearance）：
  1. **Appearance / Language**：沿用现有 theme/language（用户偏好）。后续若加字号/密度，升 `UserPreferences` DTO（保持旧字段兼容、服务端白名单）。
  2. **Connection**：显示生效 API base、传输超时/响应上限/SSE 重连、是否同源/外部；用户可见只读（或仅管理员可改，改后需重新连接/重新认证）。不要把 base URL 或任意 host 放开给普通用户（SSRF/钓鱼/凭据泄露风险）；不要显示 token。
  3. **Updates**：显示当前版本（BuildInfo）、通道、上次检查时间、可用版本；检查/下载动作调用宿主更新服务。更新 feed/公钥/签名校验属于部署/安全策略，UI 只读；版本比较与服务端签名清单分离（产品版本如 V2.270101.1 与 crate 版本不同也需分别展示）。
  4. **CUA / Computer Use authorization**：显示服务端下发的授权状态、当前允许的权限范围、过期/撤销状态；同意/撤销是用户动作，授权策略/能力清单是租户/部署策略。UI 不做"仅前端开关就能绕过服务端"的授权；审批交互继续走现有 Chat approval 流程，服务端校验工具/范围/审计。当前代码连 CUA 入口都没有，应在服务端能力与契约就绪后再渲染这一节，不要放假的开关/链接（`pages/settings.rs:48-51` 的原则）。
  5. **About / Help / Support**：version、第三方许可（如 IBM Plex OFL）、文档/GitHub/支持/更新链接目录。来自 `BuildInfo`/`product_info`，带 scheme 白名单；自托管可配置；绝不硬编码在组件内，也不作为 `UserPreferences` 字段。
  6. **Advanced/Diagnostics（可选）**：只读展示当前配置来源与校验结果（不含秘密），便于自托管排障；不要把原始 JSON/环境 dump 暴露给普通用户。
- 更新/轮询间隔的设计下限：`updates.check_interval_secs` 默认手动（0 或 null）；若允许自动检查，设置最小间隔（如 ≥ 1 小时）和随机抖动，且仅在前台/联网时；CUA 授权回调/审批超时同理有最小/最大边界。不要用 UI 里硬编码的 `setInterval`，也不要把间隔做成每用户随意值。
- 缓存/刷新语义：配置在启动、重新登录、显式"重试/刷新"、连接重建时拉取；不要每帧/每次 render 拉取（当前 PageHost 已注意避免 render 内请求；新配置也应如此）。提交写操作前显示不可用原因；配置加载失败时保留上次确认值并标注"未更新"，连接/CUA 等高风险配置失败时按失败关闭处理。偏好类（theme/lang）仍走"服务端确认才应用"的既有语义；连接/更新/CUA 不能把本地默认伪装成服务端下发值。
- 不做的建议：不把 258 个设计 token、23 个兼容色、111 个语义色、页面 id、快捷键提示、导航结构、Markdown 安全常量、CSP、协议限额改成后台键；不把品牌名暴露为租户可编辑；不为每个新数值加环境变量。可调项只保留"产品/部署意图"级别，设计尺寸在主题/字号偏好存在时由统一增量派生。

### 6.4 建议的最小配置键目录（仅设计、待契约）

| 域 | 键（示例） | 默认/边界（建议） | 来源与生效 | 消费点 |
|---|---|---|---|---|
| connection | `ui.connection.api_base` | Web 默认同源；http/https，无 userinfo/query/fragment；部署可覆盖 | 部署配置；启动/重连时 | `ClientConfig::new`；Settings 只读展示 |
| connection | `ui.connection.request_timeout_ms` / `connect_timeout_ms` / `max_response_bytes` / `sse_reconnect_ms` | 30_000 / 10_000 / 8_388_608 / 500；需有生产上下界；0 拒绝 | 部署配置；创建 client 时 | `ClientConfig`（目前默认值在 `chiron-client`） |
| updates | `ui.updates.channel` | stable（默认）/beta 等白名单 | 部署策略；可热刷新 | 更新服务；About/Update 页 |
| updates | `ui.updates.check_interval_secs` | 默认手动；自动检查建议 ≥3600 且有抖动 | 部署策略；热刷新后重排定时 | 更新服务；禁止 render 轮询 |
| updates | `ui.updates.feed_url` / 公钥/签名策略 | 官方默认；自托管可覆盖；签名/公钥属于安全不变量 | 部署配置/签名清单；启动时 | 更新检查/下载；不在 UI 编辑 |
| cua | `ui.cua.enabled` + 能力/授权范围/审批超时 | 默认关闭（fail-closed）；白名单能力；超时有上下界 | 服务端/租户策略；登录/刷新时 | CUA 入口与 Chat approval；服务端强制校验 |
| help | `ui.help.docs_url` / `support_url` / `update_url` | 品牌默认（编译期）；自托管覆盖 | 服务端 `product_info`；启动时 | About/Help/Support 链接；scheme allowlist |
| features | `ui.capabilities.<page>` | 默认全部现有 16 页；只做减法/向后兼容 | 服务端能力清单；登录时 | `NAV_ITEMS` 过滤、PageHost 创建策略；id/结构仍编译期 |

注意：`ui.cua.*`/`ui.updates.*` 不是"新增后台设置页面就能解决"——当前客户端没有对应 API、DTO、权限校验、签名/更新器与审计；应先有服务端契约/安全设计，再让 UI 消费。这与现有 `SettingsPage` 对"没有真实后端的 2FA/字体/快捷键不渲染假开关"原则一致。

## 7. 优先级与 Top 10

### P0（生产开放前）

1. **统一连接配置模型 + P0 入口（B1/R9）**：Web 同源写死、桌面 `api_base_url` 未消费、`AppShell` 无配置对象；生产网关/反代/团队版无法合法配置连接。给出解析后的 `ConnectionConfig`，保留 http/https/无凭据 URL 校验；UI 只读展示生效值。
2. **Web CSP/安全头固化（§2.3）**：补 CSP 并与现有 3 个安全头/`no-cache` 一起由构建/静态服务统一输出；处理内联脚本/样式（hash/nonce 或外置）；不能做成用户/后台配置。此项在本次范围外文件（`chiron-cli/src/web.rs`）落地，但影响 `chiron-web` 生产发布。
3. **CUA 授权/更新配置通道（§6）**：当前没有更新器、CUA 授权、对应 HTTP API/DTO 与 UI 入口；不允许用硬编码 URL/前端假开关/环境变量先顶上。先定义版本化配置/能力契约与服务端强制校验，再添 Settings 节。

### P1（生产版前收敛）

4. 默认主题/语言单一来源（A4/A5/R1）：删除无调用的 `Lang::DEFAULT=EnUs`，canonical 默认由 contract/client 导出；补 chiron-ui 与 server/client 的等式测试。
5. 品牌/版本/构建信息单一来源（A1/A3/R3/R5）：`BrandInfo` + `BuildInfo`；当前 workspace 0.1.0 与未来 V2.270101.1 分别建模；UI/Web 的标题/日志/About 从同一来源渲染。
6. 统一主题/语言写入与持久化（A8/C7/R10）：侧栏/顶栏/静态 Settings 全部走 `PreferencesService`；未认证/离线明确不保存；避免隐藏 SettingsPage 的加载覆盖本地修改。
7. 协议常量入 contract（B3/B4/R6/R7）：标题 200、分页上限 100 及 i18n 占位符；去掉页面/UI 各自复制，保留网关最终校验。
8. 传输默认参数可配置化（B2）：`ClientConfig` 的 30s/10s/8MiB/500ms 由部署配置解析，UI 只读；不要散落到 UI。
9. 链接/帮助/关于/更新入口统一目录（A9）：服务端 `product_info` 或部署配置 + 编译期品牌默认，禁止组件内 URL 和 wasm env。
10. 组件默认文案走 i18n（D1/D2）与时间/显示名一致性（B5/B6/R8）：默认 `"Copy"`/`"Close"` 不再硬编码；`format_session_time` 的 UTC 固定格式/i18n、`user_display_name` 空值回退统一。

### P2（整理即可，不建议加配置）

- 命令面板/导航/快捷键/输入行数/Home 条数等结构常量（C1-C6）保持编译期；页面注册表可做"由描述表驱动"的代码整理，测试枚举完整性。
- `GPUI_KIT_THEME_FAMILIES` 删除或换真实注册表（A7）；"跟随系统"要么实现 `ThemePreference::System` 要么修正文档（A6）。
- D3 设计尺寸仅作 token/组件默认；若后续字号偏好落地，统一乘数/增量，不逐组件配置。
- i18n 页面自有表（页面审计）与核心 127 key 的整合作为独立重构；不要为了"统一"把页面文案全部搬进核心表而破坏页面自包含。
- 侧栏宽度可拖拽等未实现功能，等有用户偏好需求再设计；当前只保留折叠和 280/56 rail。

### Top 10（按影响/确定性排序）

1. P0 统一连接配置模型与 `UiRuntimeConfig`，消除 Web/桌面两套写死（B1/R9）。
2. P0 补 Web CSP，并把安全头/CSP 设为构建期固定策略（§2.3）。
3. P0/P1 建立版本化 CUA 授权/更新配置契约与只读 UI 消费；不先做假开关（§6）。
4. P1 默认主题/语言单一来源，删除 `Lang::DEFAULT` 的英文默认（A4/A5/R1）。
5. P1 品牌/版本 `BrandInfo`/`BuildInfo` 单一来源，覆盖 0.1.0 与未来 V2.270101.1（A1/A3/R3/R5）。
6. P1 统一 Settings/侧栏/顶栏的偏好保存链路，修"侧栏切换重启丢失"（A8/C7/R10）。
7. P1 标题 200/分页 100 等协议不变量移入 contract，i18n 占位符（B3/B4/R6/R7）。
8. P1 传输超时/上限/SSE 重连从部署配置解析到 `ClientConfig`（B2）。
9. P1 服务端 `product_info` 目录管理 docs/update/help/support/CUA 链接（A9）。
10. P2/P1 组件默认文案 i18n 化 + 时间/显示名一致化（D1/D2/B5/B6/R8）。

## 8. 未发现项、边界与后续

- 未发现：业务 http(s) URL、GitHub/文档/更新/帮助/支持/CUA 入口、默认模型/Provider 名、轮询/退避/自动重试间隔、feature flag、`/v1/config`、`/v1/capabilities`、`/v1/version` 端点、`build.rs`、UI/Web 的 `env!`/`option_env!`/`std::env`。SVG 中的 `xmlns="http://www.w3.org/2000/svg"` 不是业务链接；`shell/chat_markdown.rs` 的 `https://example.com` 只在测试里。
- 未判断/留给其他审计：`pages/**` 内的页面常量（Home 的 `HOME_SESSIONS_LIMIT` 100、Usage 7 天窗口、页面 URL/模型名/Provider 标签、Settings/Profile 自有文案表等）；`chiron-gateway`/`chiron-cli` 环境变量全量（见同目录 `gateway-cli.md`）；`chiron-desktop` 的 `CHIRON_*` 环境变量与未消费 `api_base_url`（本报告仅作 R9/R2 旁证）；`chiron-client`/`chiron-store` 的完整配置矩阵（本报告只引用影响 UI 的默认值与协议限额）。
- 限制：没有运行任何 cargo 测试或全量构建（任务要求只读、不跑全量 cargo）；上述"测试守"均指阅读现有单测/守卫代码，不代表本次执行结果。没有读取 `.env`，也没有打印凭据。`chiron-web/dist` 未纳入 git，报告只检查了源码模板 `web/index.html`；实际发布产物若由脚本重新生成，需重新跑同步测试。
- 若采纳，建议的落地顺序：先做 P0 的契约/安全（连接配置对象 + CSP），再做 P1 的单源常量与偏好链路，最后才考虑把更新/CUA 配置页面接到真实后端；整个过程中不新增 UI 运行时环境变量，不把设计 token/协议/安全常量迁到数据库。
