# Chiron 旧栈退役就绪度审计（B2–B7）

- 审计日期：2026-12-30（Asia/Shanghai）
- 仓库 / 分支：`D:\desket\compare\chiron` / `gpui-kit`
- 冻结基线：`HEAD = 1068f377e088e0e67ffa6b65770419fa8c4a0121ce043e6a14318c71fe860e24`（`1068f37`）
- 门禁来源：[PRD §11（HEAD 版）](../docs/prd-gpui-kit-rewrite.md)，用 `git show HEAD:docs/prd-gpui-kit-rewrite.md` 读取；审计期间 [PRD 工作副本](../docs/prd-gpui-kit-rewrite.md) 正由另一 agent 重写，本报告不以重写中的内容为依据。
- 方法：只读盘点 `git ls-files`、`git grep`、源码、CI/脚本/部署配置及已有报告；未运行 cargo/pytest/pnpm/Go 测试，未构建，未启动浏览器/CUA，未 commit/checkout/stash/push。除本文件外未写入任何仓库文件。
- 快照限制：审计期间工作树持续有并行未提交修改（15 个 `rust/` 文件及 `docs/` 下跟踪文档；PRD 与 DSH 跟踪文档在审计过程中均被重写，涉及 provider registry、Models/Profile UI、单实例锁增强等）。这些修改**不计入**“已落地/已验收”；本报告只把 HEAD 的跟踪文件和既有报告当作可复现基线，并把 WIP 单独注明。

## 0. 结论摘要

| 批次 | 结论 | 主要原因 |
| --- | --- | --- |
| B2 Electron 壳 | **未满足** | Rust 没有安装器、自动更新、托盘、系统级 Quick Ask/快捷键、原生通知、2FA/Windows Hello，也没有旧数据迁移；Windows 安装包仍只能由 Electron + Go + Python 旧链产出。 |
| B3 Vue 页面 | **未满足** | Rust 页面是真实第一切片，但未达到逐页 parity，也没有旧路由流量证明；旧 Vue 仍是团队 Web 与旧桌面的实际页面实现。 |
| B4 Vue 整体与构建 | **未满足** | `chiron-web`/CLI 回环托管可构建、可跑，但团队 Web 部署、灰度双版本、生产数据和回滚演练均无证据；CI 仍实际构建旧 Vue。 |
| B5 Go 网关 | **未满足** | Rust 网关只有 50 条 `.route(...)` 声明，旧契约快照为 522 条 HTTP 路由；`chiron-cli` 仅 serve/migrate/health，`chiron-acp` 无 Rust 对应物，Go 更新器也仍是发布链必需项；没有按路由切流/回滚证据。 |
| B6 Python 引擎/PageIndex/数据栈 | **未满足** | Rust 引擎只有 OpenAI-compatible provider 与 3 个受限工作区工具；知识库仅 SQLite 关键词搜索，无 PageIndex/向量；SQLite v14 与旧 PostgreSQL/Alembic 30 个版本没有迁移工具或演练。 |
| B7 文档/脚本收尾 | **未满足（未到时机）** | 旧 CI、Makefile 和发布脚本仍是唯一可用的 Windows 交付链；这时删任何旧目标都会破坏门禁。现有 3 份 docs 均是当前有效文档，没有可删的旧设计稿目录。 |

**最大阻塞**：Windows 桌面的交付生命周期（安装器 → 签名 → 自动更新 → 数据迁移/回滚）和平台安全/交互 parity 尚不存在，而现有发布工作流完全依赖旧栈；即使 Web 页面已经可运行，也不能据此删除 Go/Python 数据面或 Electron 壳。

**真正可安全删除的旧栈功能/文档**：**无**。本轮没有找到同时满足“无任何当前入口引用”和“不承担在运流程/人工验收”的旧文件；详见 §8。§8.4 列出 4 个无入口的卫生候补，但它们不是本批可无条件删除项。

**证据分级**：
- **已实现且有单测源码**：单实例、DPAPI 库、Rust 网关会话/鉴权/审批、SQLite 迁移、部分页面控制器等。本次**未执行**这些测试，不能写成“本次已通过”。
- **已有公开浏览器验收（只限 Web 的特定提交）**：`f5699d3` 上 Chrome 153 / Edge 159，经真实 CLI `--web-dir` + 回环网关 + 本地 stub，页面 32/32、动作 18/18；跨页刷新一致性 0/2，且不是当前 HEAD、不是团队部署、不是桌面窗口验收。
- **未做到/未验证**：B2 的安装、更新、迁移、托盘、系统快捷键、2FA/Hello、桌面视觉/IME；B3/B4 的团队环境 parity/零流量/双版本灰度；B5/B6 的按路由、按模块 parity 与数据迁移演练。

## 1. 规模与契约基线

`git ls-files` 共 3602 个文件；以下计数为跟踪文件数，不是行数估计。

| 区域 | 文件数 | 关键构成与入口 |
| --- | ---: | --- |
| `frontend-vue/` | 879 | 168 个 `.vue`；664 个 `src` 文件，其中 55 个 view `.vue`、112 个 component `.vue`、243 个 spec/test；131 个 `electron/` 文件（64 个 `__tests__`）；构建入口 `package.json`、`vite.config.ts`、`Dockerfile`、`nginx.conf`、`electron-builder.yml`、`pnpm-lock.yaml`。 |
| `python-engine/` | 913 | 412 个 `app` 文件（agent/tools/subagent/memory/knowledge/providers/plugins/isolation/queue/shadow/media/mcp/skill 等）；473 个 `tests` 文件（469 个 `.py`）；入口 `app/main.py`、`Dockerfile`、`requirements*.txt`。 |
| `internal/` + `cmd/` | 631 + 36 | 全仓 671 个 `.go`（含 `config/`）；`internal/api` 有 439 个 Go 文件（221 个测试）；`cmd` 有 `chiron`、`chiron-cli`、`chiron-acp`、`chiron-updater` 四个入口。 |
| `desktop-local/` | 54 | 嵌入式 PG/Redis、组件（PageIndex/LangExtract）引导器、运行时 assets 准备脚本及 `tests/` 下 25 个跟踪文件。 |
| `bundled/` | 420 | 全为 `bundled/zcode-plugins` 旧插件资产；Rust 侧只有只读插件清单，无等价包加载器。 |
| `pageindex-service/` | 22 | 独立 Python 服务：adapter/index_worker/search_api/store 等 9 个测试；自己的 Dockerfile/依赖锁。 |
| `migrations/` | 33 | 30 个 Alembic revision（`0001`–`0030`）+ `env.py`/`dsn.py`/模板；另有根 `alembic.ini` 与 `requirements-migrate.txt`。 |
| `sandbox-service/` | 1 | 单文件 `service.py`，CI 独立测试执行隔离。 |

契约快照 [contract-index.json](../contracts/contract-index.json) 记录：HTTP 路由 522 条（其中 `/v1` 512 条）、Electron IPC 65 个、前端 API 路径 197 条、SSE 家族 7 个。Rust 跟踪文档 [overhand.md](../docs/overhand.md) 还记录 desktop IPC 未映射 28 个、前端 API 路径未命中 30 条；这些是旧栈范围参考，不是“全部都必须一比一保留”的结论。

## 2. B2 — Electron 壳（整体移除）

### 2.1 旧栈现存内容

- `frontend-vue/electron/`：131 个文件，64 个纯 Node 单测、67 个非测试文件；`main.cjs` 约 6400 行，负责窗口、IPC、Tray、全局快捷键、更新、生命周期、敏感存储门禁等。
- 壳依赖/功能入口（均为真实实现而非残留文档）：
  - 安装/打包：`frontend-vue/package.json` 的 `desktop:pack`/`desktop:dist`（串起 Go 网关、Go 更新器、uv/Python/Redis、Playwright、Xerj、Vite、electron-builder）；[electron-builder.yml](../frontend-vue/electron-builder.yml)（NSIS、asarUnpack、extraResources、发布配置）；[desktop.yml](../.github/workflows/desktop.yml)（Windows 打包、签名验证、包内资产断言、GitHub Release 草稿）。
  - 自动更新/签名：[main.cjs](../frontend-vue/electron/main.cjs) 内置清单/下载/增量应用逻辑，[update-check.cjs](../frontend-vue/electron/update-check.cjs)、`update-incremental.cjs`、`update-manifest.cjs`、`update-patch.cjs`、`update-pubkey.cjs`；Go [cmd/chiron-updater/main.go](../cmd/chiron-updater/main.go) 与 [build-updater.mjs](../frontend-vue/scripts/build-updater.mjs)。
  - 托盘/菜单/通知：[main.cjs](../frontend-vue/electron/main.cjs) 使用 Electron `Tray`/`Notification`，[tray-badge.cjs](../frontend-vue/electron/tray-badge.cjs) 只实现未读计数/tooltip 纯逻辑。
  - 全局快捷键/Quick Ask：[global-shortcut.cjs](../frontend-vue/electron/global-shortcut.cjs) 明确面向“快速提问”，带注册回执状态机；[quick-ask.html](../frontend-vue/electron/quick-ask.html)/`quick-ask.js`/`quick-ask-preload.cjs`/`quick-ask.css` 与 `main.cjs` 中的窗口/首快捷键注册。
  - 2FA/Windows Hello：[two-factor.cjs](../frontend-vue/electron/two-factor.cjs)、`totp.cjs`、`windows-hello.cjs`、`account-verify.cjs` 以及主进程 IPC；TOTP 密钥加密复用旧 `secrets.cjs`。
  - 秘密存储/旧数据目录：[secrets.cjs](../frontend-vue/electron/secrets.cjs) 使用 Electron `safeStorage`（Windows DPAPI）写 `userData/secrets.bin`；`main.cjs` 定义 `gh_Athenavi_chiron` 用户数据目录与 `<userData>/local` 本地数据、旧目录迁移逻辑。
  - 本地栈：`local-stack.cjs`（约 3158 行）、`components.cjs`、`runtime-install.cjs`、`data-dir-acl.cjs`、`desktop-local/` 54 个文件、`sandbox-service/service.py`、`bundled/` 旧插件与随包运行时。
- 旧链仍被执行：CI `desktop-local` job 跑 Electron 语法检查与 `node --test __tests__/*.test.cjs`；`desktop.yml` 真正执行 `pnpm exec electron-builder` 并验证安装包内 Go 网关、Go 更新器、CPython/uv/Redis/Playwright/Xerj。**单元测试的存在不等于 Rust 已替代这些能力。**

### 2.2 Rust 当前真实能力

| 能力 | 现状与证据 | 是否齐备 |
| --- | --- | --- |
| 可启动桌面程序 / 内嵌本地服务 | [chiron-desktop/src/main.rs](../rust/crates/chiron-desktop/src/main.rs) 在单实例锁后启动 `ServiceRuntime`，绑定随机回环端口、打开 SQLite、启动 Rust 网关并加载 `AppShell`；[runtime.rs](../rust/crates/chiron-desktop/src/runtime.rs) 有健康探测、优雅关闭及持久化测试源码。 | 是基础运行时；无安装/交付 |
| 单实例 | [single_instance.rs](../rust/crates/chiron-platform/src/single_instance.rs) 为独占 lock + 文件信息；HEAD 已接入并带测试，当前有未提交的 stale-lock 恢复增强 WIP（不计入基线）。 | 有实现/测试源码 |
| 仓库路径/URL/DPAPI 基础设施 | [chiron-platform/src/lib.rs](../rust/crates/chiron-platform/src/lib.rs) 只导出 `paths`、`url_policy`、`secret`、`single_instance`。[secret.rs](../rust/crates/chiron-platform/src/secret.rs) 实现 Windows `CryptProtectData/CryptUnprotectData`，带往返、entropy、平台拒绝测试。 | DPAPI 原语已有；**未接入**业务，仓库内无 `DpapiSecretStore` 的外部调用方；未读旧 `secrets.bin`/`two-factor.bin` |
| 安装器 / 签名 / 打包 / 卸载 | `rust/` 无 NSIS/MSI/安装器脚本或打包工程；[rust.yml](../.github/workflows/rust.yml) 只有 fmt、clippy、test、doc、wasm check，不产出 `.exe` 安装包、不签名、不做安装后冒烟；[desktop.yml](../.github/workflows/desktop.yml) 只构建 Electron 包。 | **缺失** |
| 自动更新/增量更新/回滚 | Rust 代码无 updater 实现；唯一出现 `chiron-updater` 的是单实例锁测试里的实例名示例。没有 Rust manifest/SHA/签名/应用器/回滚路径。 | **缺失** |
| 托盘、未读徽标、托盘菜单 | Rust 生产代码中无 Tray API/托盘模块；仅有应用内通知页/未读计数接口。 | **缺失** |
| 全局快捷键 / Quick Ask | Rust 只有窗口内 `Ctrl+K`/`Ctrl+Shift+P` 命令面板键绑定（[shell.rs](../rust/crates/chiron-ui/src/shell.rs) 的 `install_bindings`），没有 OS 全局快捷键注册，也没有 Quick Ask 输入窗口/提交 IPC。 | **缺失** |
| 原生通知 | Rust 有应用内 DB 通知（`turn_failed`/`turn_interrupted`），但无系统通知投递或托盘角标。与旧 Electron 的“托盘未读 + 系统通知”不等价。 | 部分（仅应用内） |
| 2FA / Windows Hello | Rust 页面明确标未支持后端：[profile.rs](../rust/crates/chiron-ui/src/pages/profile.rs) 的 `These capabilities have no backend yet...` 与 2FA/Windows Hello 文案；[settings.rs](../rust/crates/chiron-ui/src/pages/settings.rs) 也标注两步验证无后端。无 TOTP/HMAC 校验、恢复码、Hello/WinRT 绑定。 | **缺失** |
| 旧数据迁移 / 本地栈管理 | 旧 Electron 默认用户目录为 `%APPDATA%\gh_Athenavi_chiron`（本地数据在其下 `local`），Rust 默认是 `%APPDATA%\Chiron`（[config.rs](../rust/crates/chiron-desktop/src/config.rs)）；`chiron-cli migrate` 只创建/升级自己的 `chiron.db`，不存在旧 PG/Redis/工作区/密钥/会话导入器。旧桌面栈的 PG/Redis/PageIndex/浏览器/组件管理没有 Rust 等价管理面。 | **缺失/不等价** |
| 真实桌面窗口/交互验收 | [overhand.md](../docs/overhand.md) 记录真实 debug 启动、hydration 200、标题/单实例/退出正常，但 CUA 授权超时，**真实窗口截图、窗口内交互/视觉/IME/高 DPI 未验收**。2026-12-30 的 Chrome/Edge 报告明确仅 Web 回环页面，且未覆盖真实桌面窗口/IME。 | **未完成** |

### 2.3 B2 门禁逐项

PRD §11.3 B2 的前置条件：

1. **Rust 桌面可安装/自动更新/数据迁移真机通过**：不满足。没有安装器/自动更新器；没有旧数据迁移工具或演练结果。
2. **团队模式不依赖 Electron**：当前部署形态下基本成立（团队 Web 是旧 Vue/Go/Python 容器栈，[deploy/docker-compose.prod.yml](../deploy/docker-compose.prod.yml) 未启动 Electron）；但这只是“Electron 不是团队服务必需”，不能抵消其余未满足项。
3. **Rust 平台能力 parity（单实例/托盘/快捷键/通知/Quick Ask/DPAPI/2FA/更新/本地栈管理）**：只有单实例与 DPAPI 原语达到代码/单测层；DPAPI 未接入，其余多数缺失或不等价。**不满足。**

### 2.4 具体阻塞与推荐下一步（按优先级，可并行）

1. **先把 B2 差距变成可验收清单**：逐项映射旧 Electron 模块 + 65 个 desktop IPC 到 Rust 能力、测试和真机验收步骤，特别列出 2FA/Hello/更新/迁移/托盘/Quick Ask 的不可用状态；避免再以“有单测”替代真机门禁。
2. **补 Windows 交付链**：为 `chiron-desktop` 产出可安装制品（独立于 Electron 输出），包含版本/图标/文件清单、代码签名、安装/卸载/升级冒烟和产物 SHA 校验；在独立 workflow 中验证，不覆盖旧发布链。
3. **先做数据迁移工具与回滚**：定义旧 `gh_Athenavi_chiron/local`（PG/Redis/文件/密钥/偏好）到 Rust `%APPDATA%\Chiron`（SQLite v14 + 文件）的字段映射，制作只读导出/导入校验器和双份备份回滚演练；先做真实数据副本 dry-run，再做 canary。
4. **实现并验证更新/回滚**：设计签名清单（版本、SHA、签名、兼容范围）与增量/全量应用器，覆盖 N→N+1、失败回退、断电/占用处理；保留 Go updater 与 Electron 实现直到 Rust 路径在同机真机验收。
5. **平台 UX/安全 parity 分批实现**：托盘与未读角标 → 原生通知 → OS 全局快捷键/Quick Ask → 2FA/Windows Hello；每项都需 Windows 真机数据/重启验证。DPAPI 接入 provider secret 存储并验证旧 DPAPI blob 兼容，而不是只保留原语模块。

## 3. B3 — Vue 页面（按页）

### 3.1 旧栈现存内容

- `frontend-vue/src/views/` 55 个 view `.vue`（含 `admin/` 17 个、`sessionmap/` 9 个）、`components/` 112 个 `.vue`、243 个 spec/test；另有 69 个 composable、11 个 store、52 个 API 文件、54 个 locale 文件（`git ls-files` 统计）。
- 路由真实覆盖 `/chat`、`/models`、`/agents`、`/skills`、`/billing`、`/billing/prices`、`/api-keys`、`/media`、`/plugins`、`/knowledge`、`/knowledge/:id`、`/memory`、`/notifications`、`/market`、`/admin/*`、分享/邀请/密码/启动/错误页等（[router/index.ts](../frontend-vue/src/router/index.ts)）。
- CI 仍在跑旧前端 lint、UI contracts、typecheck、unit（fast+full）、packaging smoke、Vite build；[desktop.yml](../.github/workflows/desktop.yml) 也用它构建旧桌面渲染层。因此 B3 页面源码与构建不能按“没有入口”删除。

### 3.2 Rust 当前真实能力（按域）

Rust 现在不是只有 4 个页面：`PageHost` 有 16 个槽位（15 个导航页 + Login），Chat 内建（[page_host.rs](../rust/crates/chiron-ui/src/shell/page_host.rs)）。但这些是真实第一切片，不是完整 parity；跟踪文档 [dsh-visual-redesign.md](../docs/dsh-visual-redesign.md) 明确写着“完整 parity 与真实 E2E 待继续”。文档快照可能滞后于 WIP（例如 Chat 已有 [chat_markdown.rs](../rust/crates/chiron-ui/src/shell/chat_markdown.rs)；Profile/Models 有未提交改动），因此下表只列源码注释/当前浏览器报告能确认的边界：

| 页面/域 | 已接真实能力 | 仍未完成/限制 |
| --- | --- | --- |
| Chat（内建） | 会话/消息、回合、SSE text/thinking、工具卡与审批/取消、历史回放、Token 用量；Markdown 渲染源码已存在；Chrome/Edge 真实回复与登录后聊天已验证。 | 待审批刷新/重启恢复、并行工具、审批超时/重试、断流恢复/重连仍未实现或未验证；Token 用量不持久化；附件等未验证；桌面窗口与 IME 未验收。 |
| Home | 当前用户、真实最近会话、新建会话、真实 usage 摘要；浏览器观察到 3 条会话及用量数字。 | 更丰富工作台/模型分布等未做；依赖其他域；视觉/交互只完成两浏览器部分验收。 |
| Workbench | 受守卫工作区只读文件树与预览；真实 `/v1/workspace/tree`、`/file`。 | 编辑保存、搜索、Git、终端无；共享工作区是部署级而非按用户；浏览器只验证两个只读动作。 |
| Knowledge | KB/文档 CRUD、分页、SQLite `LIKE` 关键词搜索。 | 上传解析、embedding/向量、PageIndex、语义检索、引用/分享/权限未做；源码明确仅纯文本/Markdown。 |
| Memory | 手工记忆 CRUD、用户/会话范围、标签、关键词检索、purge。 | LLM 自动抽取/摘要、embedding/向量、冲突整理、保留策略未做。 |
| Skills | 用户自建文本指令技能 CRUD、启停、搜索；启用指令作为 Agent 回合临时 system 上下文（上限/字节约束）。 | 无本地目录加载、远程安装/发现/升级、动态工具/MCP/沙箱执行；`source` 恒为 manual；浏览器已复现 Market 安装后已加载 Skills 不自动刷新（0/2）。 |
| Agents | Agent Profile CRUD/启停/删除、同步 one-shot run API/客户端、instructions 注入；浏览器观察到真实 Profile 与 CRUD 控件。 | UI 未提供 run 入口；无异步任务、取消、运行历史；model/tools 字段保存后不改变运行配置；共享/导入导出等无。 |
| Plugins | 只读运行时工具清单、用户级工具启停偏好；浏览器观察到真实 3 工具/Provider 信息。 | MCP（stdio/HTTP）、外部插件安装/卸载/OAuth/启停/allowlist/持久化未做。 |
| Market | 部署级本地 JSON 索引、搜索/分页、仅纯数据 Skill 安装（checksum 校验，安装为未启用）；浏览器验证本地安装 201。 | 远程 HTTP 源、来源 CRUD、Agent/Plugin 安装、下载/升级/卸载、签名信任链无。 |
| Media | 元数据列表/详情/内容、文本与图片（PNG/JPEG/WebP/GIF）JSON base64 上传、真实文件落盘、删除；浏览器验证文本上传。 | 原始二进制下载/图片响应、签名 URL、缩略图/转码、二进制上传 UI/拖拽、文件夹/标签/移动/复制/分享、分块上传无；单文件 512 KiB；无把媒体内容注入 Provider 的链路。 |
| Notifications | 应用内 DB 通知（`turn_failed`/`turn_interrupted`）、分页/未读/已读/删除等；浏览器有真实未读。 | 无系统原生通知/托盘角标、无客户端创建/推送；生产事件类型有限；部分页面操作未覆盖。 |
| Billing | turn token 聚合、范围/状态/日分桶；浏览器显示真实 42/18 token、明确未配置价格。 | 定价/成本/预算/付款/导出无；无价格时不显示金额（符合诚实边界）。 |
| Models | 当前 Provider 安全只读展示与真实探活；浏览器实测 probe 200。HEAD 另有部署级 Provider registry 路由/存储。 | 完整多 Provider/密钥池/模型目录/会话级模型选择/密钥录入尚未闭环；当前工作树有 Models/registry WIP，不能算已验收；不复现密钥明文。 |
| Profile | 当前身份/角色/只读偏好/真实 logout；浏览器验证退出并进入 LoginPage。 | 2FA、Windows Hello、API key 管理明确无后端；账号编辑/改密相关 WIP 不计入本报告完成度。 |
| Settings | 主题/语言服务端偏好读写并持久化；浏览器验证 reload 后保留。 | 2FA、字体缩放、键盘快捷键、Provider/API 连接等未在 Settings 落地；阿拉伯语卡片在两浏览器显示缺字方框。 |
| Login | 口令登录 API、回环 local owner 免密 bootstrap、会话检查/logout、错误分类；浏览器实测自动 local bootstrap 与 Logout→LoginPage→本机 owner 点击成功。 | 找回密码/2FA 未做；口令登录、注销后非本机账号等浏览器覆盖有限；无团队 SSO/邀请登录的等义流程。 |
| Admin | 用户列表/搜索/角色修改（同事务审计）与审计列表；浏览器验证真实加载 2 用户、1 条审计。 | 仅 Users/Audit；其他管理分区未实现且页面明示；无用户删除/禁用/邀请/重置口令等。 |

### 3.3 浏览器验收的真实边界

- **已有一个针对 Web 的真实 Chrome/Edge 验收**，不是“完全没有浏览器证据”，也不是“全是旧截图”。报告见 [dsh-visual-e2e.md](dsh-visual-e2e.md) 与 [dsh-visual-e2e.json](dsh-visual-e2e.json)：
  - 被测提交 `f5699d3`（在当前 HEAD `1068f37` 之前，HEAD 多了一个 client API commit；当前工作树还有 WIP）。
  - 15 导航页 + Chat，两浏览器页面检查 32/32；9 个动作/浏览器共 18/18；SSE 聊天、local owner 登录、偏好持久化、本地 Market Skill 安装、文本 Media 上传、Models 探活均真实请求回环 CLI；无 console.error/异常/HTTP 错误。
  - 仍确认 **Skills 跨页刷新 bug**（安装后旧缓存，0/2）、Settings 阿拉伯语缺字、重复 bootstrap POST；Chat 历史工具卡/审批/取消/失败重试、大量页面 CRUD、无权限/离线状态、RTL、桌面窗口/IME 均未在该轮验收（报告 §8）。
  - 上一提交 `e98cc1c` 曾因 wasm `SystemTime` panic 阻断，已由 `ca7f142` 修复并留存 [阻断报告](dsh-visual-e2e-wasm-clock-blocker.md)。不可把旧阻断当现状，也不可把修复后特定提交当当前 HEAD。
- 这次验收是**本地回环 + 本地假 provider/seed**，不是团队 Web、真实域名/TLS、生产数据或真实外部 LLM；不能替代 B4 灰度门禁。

### 3.4 B3 门禁与阻塞

PRD §11.3 B3 要求“对应页面在 `chiron-web` 有 UI 集成测试与 parity 验收；旧路由访问日志确认无流量；旧 Vue 仍由旧构建产物服务，不在桌面壳删除时提前删源码”。逐项：
- 逐页 UI 集成测试/parity：**不满足**。有真实第一切片和特定提交的浏览器冒烟，但大量功能仍缺失，且页面表/浏览器范围明确未覆盖。
- 旧路由访问日志无流量：**无证据**。仓库没有生产访问日志或流量数据；不能从代码外推断为零。
- 删除顺序/保留旧 Vue 产物：**保持现状**。旧 Vue 仍由 CI/desktop 构建，团队 Web 仍由它服务。

### 3.5 推荐下一步（按优先级，可并行）

1. 在并行 WIP 落盘后锁一个干净 HEAD，修复 Skills 刷新和阿拉伯语字体问题；用干净 worktree 重跑当前 `f5699d3` 的 Chrome/Edge 全流程并记录新 HEAD。
2. 把已有的一次性浏览器脚本固化为可重复测试入口（含一页/动作断言、console/HTTP/存储检查、截图/SHA 证据），接入 Rust CI；不要只保留手工报告。
3. 建立逐页 parity 矩阵：旧视图/路由/API → Rust client/gateway/store/UI 测试 → 验收状态；优先填 Chat（审批恢复/重连）、Workbench、Knowledge/Media 等实质缺口，不用第一切片充当完成。
4. 为旧 Vue 路由接入真实生产访问日志/聚合（含 `/s/:token`、`/share/:id`、admin 路由），定义“连续观察窗口无流量”的证据格式，再允许逐页删除。
5. 在无等价后端前保持隐藏/禁用/诚实说明，不添假开关；对不迁移的 SaaS/付费页先由产品明确退出范围，减少无意义 parity 工作。

## 4. B4 — Vue 整体与构建

### 4.1 旧栈现存内容

- `frontend-vue/` 879 个文件：`src/` Vue 源码、`public/`、`scripts/`（32 个质量/构建脚本）、`vite.config.ts`、`vitest.config.ts`、`tsconfig*`、`eslint.config.js`、`pnpm-lock.yaml`、`Dockerfile`、`nginx.conf`、`security-headers.conf`。
- 构建/服务证据：CI（`frontend` job、`supply-chain`、`release-preflight`）、Nightly 的 `Frontend (full suite)`/`Frontend stability`、Desktop 的 Vite build 与 electron-builder。[frontend-vue/Dockerfile](../frontend-vue/Dockerfile)/[nginx.conf](../frontend-vue/nginx.conf) 是旧 Vue 的独立 Web 容器配置；Go 网关另有 `CHIRON_WEB_ROOT` 可选 SPA 托管（[internal/api/web_static.go](../internal/api/web_static.go)），`deploy/docker-compose.prod.yml` 的 Caddy 反代到 Go gateway。旧 Vue 产物同时供 Electron 桌面与这些 Web 形态使用。

### 4.2 Rust 当前真实能力

- [chiron-web/src/lib.rs](../rust/crates/chiron-web/src/lib.rs)：wasm 入口，按页面同源 origin 构造真实 `HttpChironClient`，失败退回静态 `AppShell`；嵌入字体与布局；有 wasm 目标 check。
- [rust/crates/chiron-web/scripts/build-wasm.ps1](../rust/crates/chiron-web/scripts/build-wasm.ps1)：可产出 `dist/`（wasm/JS/index.html）；[chiron-cli/src/web.rs](../rust/crates/chiron-cli/src/web.rs) 可在 `serve --web-dir` 下同源托管 SPA/静态资源、API 仍走 Rust 网关；有 `chiron-cli` 回归测试。
- [rust.yml](../.github/workflows/rust.yml) 只执行 `cargo check -p chiron-web -p chiron-client --target wasm32-unknown-unknown`，**不运行** release wasm 构建、不跑浏览器 smoke、不部署团队 Web。
- 2026-12-30 的浏览器报告证明在特定提交上可实际加载/使用 Rust wasm UI（回环 CLI + 本地 stub）；这是“可构建/局部可用”的证据，不是“团队 Web 稳定/可灰度”。

### 4.3 B4 门禁与阻塞

门禁：`chiron-web` wasm 团队 Web 稳定 + 灰度 2 个版本。当前：
- 团队部署：**未满足**。无可信域名/TLS/反代/多用户环境下的 Rust Web 稳定运行报告；旧 `deploy/` 与 `frontend-vue/Dockerfile` 仍指向旧 Go/Python 栈。
- 两版本灰度：**未满足**。没有两版本并行、流量分配、回滚配置/演练或版本化证据。
- 构建/CI：**未满足于删除条件**。Rust workflow 不构建/部署 Web；旧 Vue CI 仍是门禁和发布前提。
- 浏览器验收：**已有 Web 特定提交的 Chrome/Edge 证据**，但未覆盖真实团队、外部 LLM、两浏览器以外的兼容、移动/高 DPI/长时性能和最新 HEAD/WIP。
- 结论：**保留整个 `frontend-vue/`，不能现在删除或停掉旧构建。**

### 4.4 推荐下一步（按优先级，可并行）

1. 将 Rust release wasm 构建 + CLI 同源托管 + 浏览器 smoke 做成独立、可重复的 CI job；先用本地 stub 锁定回归，再逐步替换假数据为可控真实测试账号。
2. 建立 team staging：用 Rust CLI/网关 + 真实多用户/真实数据库副本跑一个非生产环境，验证登录、会话、SSE、权限与重启恢复；覆盖真实域名/TLS 和反向代理。
3. 定义两版本灰度/回滚契约（版本标识、路由分流、SQLite 备份、回滚步骤）并做一次演练；没有演练前不标记 B4 满足。
4. 并行补齐团队模式关键缺口（Go/Python 侧的邀请/权限/知识/工作区等 Rust 等价物，按 B3/B5/B6 矩阵），不要把桌面单机能力当作团队 Web 的替代。
5. 保持旧 Vue 构建和部署到新栈 stage/canary 稳定两个版本后再讨论 B4 删除；删除 CI 旧前端构建必须与新 Web 发布链同 PR 切换并由 `check_ci_gates.py` 验证。

## 5. B5 — Go 网关

### 5.1 旧栈现存内容

- 671 个 `.go` 文件：`internal/` 631 个（`internal/api` 439 个，其中 221 个测试）、`cmd/` 36 个；`config/` 还有配置/环境别名等。
- 入口与能力：
  - `cmd/chiron`：生产/团队网关，含 schema mismatch/degraded 模式，接入 PG、Redis、迁移校验、所有路由。
  - `cmd/chiron-cli`：`start/stop/restart/status/logs/config/state/run` 等运维命令（文件见 `cmd/chiron-cli/`）；Rust CLI 无等价命令集。
  - `cmd/chiron-acp`：ACP（JSON-RPC stdio）前端，映射会话/流式事件到 ACP（[cmd/chiron-acp/main.go](../cmd/chiron-acp/main.go)）；Rust 无 ACP crate/二进制。
  - `cmd/chiron-updater`：Windows 更新应用器；Rust 无等价实现。
- 旧 API 设计切面远多于 Rust：`internal/api` 还包含 account_security、billing_*/pricing、checkpoint_*、collab_*、im_handler、jobs、plugin/oauth、project git、subagent、admin monitors/ops、shares、personas、audio、zcode 插件等。这里没有逐条判断哪些应退役，因此不能直接以目录为删除单位。

### 5.2 Rust 当前真实能力

- `chiron-gateway` 模块覆盖认证/会话/事件、审批/取消、消息/回合、偏好、用量、模型（单一/Provider registry WIP）、知识/记忆/技能/Agent/插件清单/本地 Market/通知/媒体/工作区读取、admin Users/Audit；路由声明在 [router.rs](../rust/crates/chiron-gateway/src/router.rs)（50 个 `.route(...)` 声明，含单路由多方法；旧快照是 522 条 HTTP 路由）。
- 鉴权为 bearer/JWT-like 会话、RBAC、本地 owner、bcrypt→Argon2id 兼容；存储以 `chiron-store` SQLite 为主，不是 PG/Redis。
- 业务能力边界由模块文档明确：知识库只有关键词检索；记忆只有手工；技能无远程安装/运行；市场是本地只读 JSON + Skill 数据安装；admin 只有 Users/Audit；媒体无签名 URL/缩略图/二进制响应；这些是真实路由而非 mock，但与旧 Go/Python 功能面差距明显。
- `chiron-cli` 的 HEAD 命令只有 `serve`、`migrate`、`health`（[args.rs](../rust/crates/chiron-cli/src/args.rs)）；无 start/stop/status/logs/config、无 ACP、无 installer/updater 维护命令。

### 5.3 B5 门禁与阻塞

门禁：Rust gateway/engine/client 接管全部灰度路由并有回滚演练；`chiron-cli`/`chiron-acp` 已有 Rust 对应。
- 路由接管/回滚演练：**未满足**。没有按 `/v1/auth` → `/v1/sessions` → `/v1/agent`+`/v1/events` → `/v1/admin` 的灰度切换记录、反向代理回滚配置或演练报告。
- CLI/ACP：**未满足**。CLI 只有 3 个子命令，ACP 完全缺失；Go updater 仍由桌面发布链构建。
- 依赖链：旧桌面和团队 Web 都仍调用 Go 网关；Python 集成测试也依赖 Go `/v1/internal/*`（[ci.yml](../.github/workflows/ci.yml) 的 integration job 起真实 Go gateway）。因此 B5 不能早于 B2 与团队 Web 切换，也不能先删 `go.mod`/`.go-version`/Go job。
- 计数对比只作方向性证据（旧 522 条包含 SaaS/旧接口/重复 mount 等，并非都该移植）；真正判据是逐路由行为与流量，而非把 522 条全部照搬。

### 5.4 推荐下一步（按优先级，可并行）

1. 做“路由处置矩阵”：以 `contracts/http-routes.json` 522 条为输入，逐条标注 Rust 已有/待实现/产品决定不保留/旧端仅保留；写清 owner、客户端版本、E2E/测试证据，避免用总数估算完成度。
2. 按 PRD 切流顺序先做 auth→sessions 的黑盒 conformance（真实 HTTP/SSE、权限/租户隔离、错误形状），把 Rust 网关放到回环/测试反代前，记录可回滚切换与对照结果。
3. 为 `chiron-cli` 的 start/stop/status/logs/config/state 及独立进程管理补验收或用明确演进计划淘汰；ACP 要么新增 Rust crate/二进制并跑 editor 兼容测试，要么由产品确认 ACP 退出范围，不能默认删除。
4. 将 Python 对 Go `/v1/internal/*` 的依赖解耦（改走 Rust engine 或保留过渡桥），否则 B5 删除会打断 Python 集成/运行。
5. 只有某路由灰度窗口内两套实现对照通过、遥测确认旧路由零流量且反代回滚演练通过后，才在独立 PR 删对应 Go handler/tests/CI wiring；`check_ci_gates.py` 必须在同一变更中更新。

## 6. B6 — Python 引擎 / PageIndex / 数据栈

### 6.1 旧栈现存内容

- `python-engine/app` 412 个文件：67 个 `agent`、66 个 `tools`、33 个 `api`、24 个 `subagent`、18 个 `gateway`、17 个 `memory`、15 个 `knowledge`、15 个 `providers`、12 个 `plugins`、11 个 `isolation`、11 个 `queue`、11 个 `shadow`、8 个 `media`、8 个 `backends`、7 个 `mcp`、6 个 `skill` 等；`tests` 473 个文件（469 `.py`）。
- 职责不只是模型调用：agent runtime/计划/压缩/恢复、子 Agent、工具执行与审批/取消、隔离/沙箱、记忆与摘要/冲突、知识库与 PageIndex、队列/后台任务、影子工作区/checkpoint、MCP/插件 OAuth、媒体分析/上传、providers（Anthropic/OpenAI 等）、IM 等。
- `pageindex-service` 22 个文件，独立 Dockerfile、Redis 存储/worker/adapter/search API、9 个测试；`deploy/docker-compose.prod.yml` 仍运行 pageindex-service/worker，配置 `KNOWLEDGE_SERVICE_URL`。`python-engine/requirements.txt` 中实时直连 `pageindex` 包被注释（pip 冲突风险），但独立服务和部署引用仍在；两者不能混为“PageIndex 已删除”。
- 数据/迁移：30 个 Alembic revision；CI `schema` job 校验单 head/离线渲染，`integration` job 在真 PG/Redis 上执行迁移；部署有独立 migrate job。`migrations/`、`alembic.ini`、`requirements-migrate.txt` 均仍被直接引用。

### 6.2 Rust 当前真实能力

- `chiron-store`：SQLite schema v14（[migrations.rs](../rust/crates/chiron-store/src/migrations.rs)），v1–v14 顺序迁移，含会话/消息/回合/事件、用户/令牌/设置、偏好、通知、记忆、知识库/纯文本文档、技能、Agent Profiles、审计、媒体元数据、工具偏好、模型 Provider；这证明 Rust 有真实持久化和测试，但只是单机 SQLite。
- `chiron-engine`：OpenAI-compatible 流式 provider、工具注册/审批/取消、回合 runtime、workspace 工具；工作区工具仅有 `list_files`/`read_file`/`write_file`（[workspace.rs](../rust/crates/chiron-engine/src/workspace.rs)）。
- 知识/记忆/技能/Agent 在 Rust 的边界见 §3 和模块文档：知识库仅 SQLite `LIKE` 关键词检索；记忆手工；无 PageIndex/embed/citation；无自动抽取/摘要/冲突；无影子工作区/checkpoint/Git、无 MCP、无隔离执行、无队列/后台任务体系、无 IM/audio 等。
- `chiron-cli migrate` 只创建/升级 `chiron.db`，既不读取旧 PG，也不导入旧本地数据；没有任何旧数据复制/校验/回滚工具。
- `runtime` 打包：旧桌面/团队仍把 Python engine、migrations、uv/CPython/Redis、PageIndex 等放进安装包或容器；Rust desktop 只启动本地 SQLite + Rust gateway。

### 6.3 B6 门禁与阻塞

门禁：对应模块 Rust parity；知识/PageIndex 迁移完成；团队 PG 数据迁移演练。当前三项均**未满足**。
- 功能 parity：**远未满足**。Rust 引擎工具/agent 能力是子集；旧 Python 的 412 个 app 文件和大量 tests 不是可忽略的“冗余”。
- 知识/PageIndex：**未满足**。Rust 只有关键词检索和文本 CRUD，无向量/PageIndex/引用；无检索质量对比数据。
- 数据安全/迁移：**未满足**。SQLite user_version 与 Alembic/PG 是不同 schema/引擎；没有导出/导入/校验/回滚或 canary 稳定记录。按 PRD “不毁数据”，这本身就是硬阻塞。
- 继续保留：`python-engine`、`pageindex-service`、`migrations`、Alembic/CI/部署配置及现有数据。禁止以“Rust 有某张表/某 API”为由删掉旧 Python 模块。

### 6.4 推荐下一步（按优先级，可并行）

1. 冻结一份真实旧数据快照（生产脱敏副本或高保真 fixture），建立 PG→SQLite v14 的只读导出/字段映射/计数与哈希对账；先跑 dry-run，不写目标生产库。
2. 设计并演练回滚：备份/恢复点、双写/停机窗口、失败回退、旧账号/密码摘要/令牌/媒体/工作区的迁移语义；验收必须包含重启复用、权限隔离和失败回滚。
3. 建立知识与 PageIndex 质量基线（固定文档集、查询集、引用/命中率/延迟/失败率），再决定 Rust 需要的关键词/embedding/检索能力；无基线不能宣称“知识库已迁移”。
4. 给 Python 模块做优先级矩阵（agent/tools/subagent、memory、knowledge/PageIndex、media、mcp/plugins、queue、shadow/checkpoint、providers 等），明确保留/淘汰范围与对应 Rust 组件；优先移除对 Go 内部 API/PG/Redis 的依赖前先完成模块 parity。
5. 将 `chiron-store` 迁移测试扩展为“旧数据导入兼容 + 新数据升级”两条链；在 canary 稳定、回滚演练通过前保留 Alembic schema job 与旧代码。

## 7. B7 — 文档/脚本/清理收尾

### 7.1 旧文档/脚本与 Rust 入口现状

- `docs/` 只有 3 个跟踪文件：[prd-gpui-kit-rewrite.md](../docs/prd-gpui-kit-rewrite.md)、[overhand.md](../docs/overhand.md)、[dsh-visual-redesign.md](../docs/dsh-visual-redesign.md)。三者均为当前有效文档（PRD 正在重写）；没有可单独删除的旧规划设计稿目录。其他 `.md` 多在旧栈代码子树内，应随所属代码批次处理。
- 根 `scripts/` 66 个跟踪文件；`.github/scripts/changelog.mjs` 另属于发布流程。旧栈构建/验证/发布脚本仍是当前唯一可交付路径，示例见 §8。
- `Makefile` 全部是 Go/Python/Vue/Legacy Docker 目标；**没有 Cargo/Rust 构建或 Rust 桌面打包目标**。`make check` 仍调用 `check-go`，`check-ci-gates` 仍强制旧 CI 门禁。
- Rust 验证目前靠直接执行 `cargo`（[overhand.md](../docs/overhand.md) 的“验证命令”）与 [rust.yml](../.github/workflows/rust.yml)，尚未收敛到可替代旧 Makefile 的统一发布入口。

### 7.2 B7 门禁与阻塞

PRD §11.3 B7 要求每个删减点有引用检查与 CI 验证，旧发布/CI/脚本目标在最后清理。当前：
- 旧 CI/Makefile/部署/脚本仍是实际构建链，提前删会让现有桌面/团队发布、维护和测试失效；`check_ci_gates.py` 会直接因缺少 Go/PageIndex/Sandbox 门禁报错。
- 没有 Rust 等价发布入口能替代 `.github/workflows/desktop.yml` 与其所调用的 20+ 脚本。
- 文档清理可小步进行，但当前 3 个 docs 都重要且有并发重写，不应删除。B7 整体**未满足**，属“必须后置”。

### 7.3 推荐下一步（按优先级，可并行）

1. 保留现有 docs 与 PRD 重写成果，等并行修改落定后只更新真实状态/索引；不要把报告或历史验收（如旧阻断证据）当垃圾清掉。
2. 在删除任何旧目标前新增 Rust 等价入口（build/test/package/installer/update/verify/health）并让 CI 真正调用；验收是产物形状、Windows 真机安装/升级和回滚，而不只是 `cargo test`。
3. 同步迁移 CI：新 Rust package/release/sign/browser job 上线并通过两个发布周期后，再在独立 PR 移除旧 job；同一 PR 更新 `scripts/check_ci_gates.py`，禁止先删门禁后补自检。
4. 为每个 B2–B6 删除 PR 附：旧路径无引用证据（`git grep`）、对应替代验收链接、契约/脚本/CI/部署更新、回滚；由 `git diff` 审查而非只看单测。
5. 仅做低风险卫生清理时，独立小 PR + 保留历史证据；不以“目录大”或“没有 import”作为批量删除依据。

## 8. CI / Makefile / 脚本 / 部署依赖盘点与安全清理

### 8.1 Workflows（5 个，4 个服务旧栈；Rust CI 不交付）

| Workflow | 旧栈服务内容 / 是否可删 |
| --- | --- |
| [ci.yml](../.github/workflows/ci.yml) | 15 个 job：`go`、`go-windows`、`engine`、`evals`、`frontend`、`desktop-local`、`pageindex`、`sandbox-service`、`schema`、`integration`、`supply-chain`、`container-scan`，以及旧 `check_ci_gates`、条件 `release-preflight`（完整 `ci-smoke` + 构建 Go gateway/updater）。**不能删或关掉。** |
| [desktop.yml](../.github/workflows/desktop.yml) | Electron Windows 打包、签名验证、发布；调 `prepare_uv/python/redis/browsers/xerj`、`verify_after_build_lib`、`publish_release`、`build-gateway`、`build-updater`。**这是当前唯一 Windows 发布链，不能删。** |
| [nightly.yml](../.github/workflows/nightly.yml) | 旧 Vue 全量单测 + Vite build + 稳定性轮次；Python 引擎稳定子集 + Redis。**不能删。** |
| [evals-nightly.yml](../.github/workflows/evals-nightly.yml) | 真 PG/Redis + Alembic + 旧 Go gateway + Python engine + 真实模型 evals。**不能删。** |
| [rust.yml](../.github/workflows/rust.yml) | 唯一纯 Rust job：fmt/clippy/test/doc/wasm32 check。**保留且需扩展**；不生成安装包、不跑浏览器/桌面/更新验收，不能作为删旧 CI 的替代证据。 |

`ci-gates` job 自身运行 [check_ci_gates.py](../scripts/check_ci_gates.py)，后者明确要求 `.go-version`、gofmt/golangci-lint/govulncheck、`-race`、Windows Go job、pageindex/sandbox/supply-chain job 等；删除任何旧 CI 项会先触发它失败，必须先更新该守卫与门禁批准记录。

### 8.2 Makefile 与根脚本（全部当前服务旧栈或有运维用途）

- `Makefile` 32 个目标：`build/run/test/lint/fmt/dev` 全是 Go；`check-go`、`check-py`、`coverage`、`check-web`、`smoke`/`smoke-fast`、`release-ready`、`integration`、`integration-static`、`verify-after-build*`、`check-all` 全部验证旧栈；`check-ci-gates` 还强制旧门禁；`docker-build`/`docker-run` 指向旧容器。
- 根 `scripts/`：
  - **CI/门禁/发布验证**：`check_ci_gates.py`、`ci-smoke.sh`、`check-release-ready.sh`、`check_migration_head.py`、`check_tool_policy_parity.py`、`check_error_code_keys.py`、`check_source_encoding.py`、`check_comment_hygiene.py`、`check_compose_env.py`、`check_licenses.py`、`check_endpoint_coverage.py`、`check_input_guard_parity.py`、`dep_audit.sh`、`test-stability.sh`、`install-git-hooks.sh`、`tests/test_*.py`（pytest 自动发现）。即使有的只由手工/CI 某一入口引用，目前仍服务旧代码约束或验收，不能批量删。
  - **发布/更新/更新器/安装相关**：`sign-windows.ps1`、`new-codesign-cert.ps1`、`publish_release.py`、`generate-update-key.mjs`、`sign-update.mjs`、`build-file-manifest.mjs`、`analyze-update-diff.mjs` 及其测试；被 desktop workflow/package/electron 更新代码/测试引用或为发布操作手册入口。**不能删。**
  - **旧本地栈/本地运维/验收**：`desktop_smoke.py`、`verify-after-build.sh/.ps1`、`verify_after_build_lib.py`、`desktop-local/scripts/prepare_*.py`（在 `desktop-local`）、`scripts/integration/*`、`scripts/cli/*`（旧 Alembic 管理 CLI）、`run.py`、`backup.sh`/`restore.sh`、`init.py`。仍服务旧本地栈/团队/部署流程或有自身手工 usage，不因“没有 import”而删除。
  - **团队/R2/性能**：`team_acceptance.py`、`team_smoke.py`、`r2_mount_bench.py`、`service_identity.py`、`bench_sandbox.py`、`projfs_enable.ps1`、`scripts/perf/*`；服务旧团队主机/集成验收或 PRD 明确保留的性能采集，不能按“旧”删除。
  - **契约/清理工具**：`extract_contracts.py`、`comment_cleanup.py`；前者仍被 Rust 文档/契约流程引用，后者是 B1 清理工具，保留。
  - **前端脚本（`frontend-vue/scripts/`，32 个）**：`build-gateway.mjs`/`build-updater.mjs`/`ci-typecheck.*`/`pick-registry.mjs`/`set-version.*` 以及 `check-*.mjs` + baseline 被 `package.json`、CI、desktop 或彼此引用；**不能随 B3 先删**。
- 因此根脚本“无引用”不等于可删：人工 runbook、pytest 自动发现、被 package 命令间接调用都是引用方式。

### 8.3 部署/根配置

| 文件/组 | 当前用途（证据） | 结论 |
| --- | --- | --- |
| [deploy/docker-compose.prod.yml](../deploy/docker-compose.prod.yml) | Caddy → Go gateway → Python engine → PageIndex service/worker，PG/Redis/migrate 服务；仍被团队生产部署使用。 | 保留 |
| [deploy/gateway.Dockerfile](../deploy/gateway.Dockerfile) / [migrate.Dockerfile](../deploy/migrate.Dockerfile) / [Caddyfile](../deploy/Caddyfile) / `prod.env.example` / `prometheus-alerts.yml` | 分别构建 Go gateway（含 migrations）、Alembic 镜像、反代、团队环境与 Python/网关监控。 | 保留 |
| [deploy/windows/backup.ps1](../deploy/windows/backup.ps1)、`install-autostart.ps1`、`uninstall-autostart.ps1` | 明确基于 `%APPDATA%\gh_Athenavi_chiron` 与 embedded PostgreSQL/Redis、Electron 自启动；是旧 B2 运维，替换后才可删。 | 保留 |
| `deploy/wsl/.wslconfig.example` | 旧开发/容器构建资源参考。 | 保留 |
| [docker-compose.integration.yml](../docker-compose.integration.yml)、[alembic.ini](../alembic.ini)、`requirements-migrate.txt`、`config/`、`go.mod/go.sum`、`.go-version`、`.env.example`、`.dockerignore` | 旧 Go/Python 集成、迁移、配置、依赖审计与构建版本固定；CI/Makefile/脚本直接引用。 | 保留 |
| [frontend-vue/Dockerfile](../frontend-vue/Dockerfile)、[nginx.conf](../frontend-vue/nginx.conf)、[security-headers.conf](../frontend-vue/security-headers.conf)、`electron-builder.yml` | 团队 Web 镜像和旧桌面打包。 | 保留 |

### 8.4 安全清理结论与“准候选”

**结论：当前可立即安全删除、且不影响旧栈运行/验收的旧文件、脚本或功能代码为“无”。** 旧功能目录（B2–B6）全部仍有在运依赖，不能删；旧文档只有 3 份有效文档，无可删旧设计稿。

以下仅是根据“仓库引用”发现的卫生候补，**未达到本报告的安全门槛**，不建议在本批删除：

| 候补 | 引用证据 | 为什么不是安全删除项 / 建议 |
| --- | --- | --- |
| [scripts/test_unified_mode.sh](../scripts/test_unified_mode.sh) | 本报告新增前全仓 `git grep -F` 0 引用；不在 workflows/Makefile/package/tests；内容硬编码 `cd X:/project/Chiron`（当前工作区不在该路径）且是手工 Go/Python 统一 DB 模式脚本。 | 很可能是过期手工 runbook；但“无引用”不等于所有外部操作记录不存在。属 B1 卫生候选，应 owner 确认后单独小 PR 删除或改写成真实入口，不阻断 B2–B6。 |
| [frontend-vue/scripts/_analyze.mjs](../frontend-vue/scripts/_analyze.mjs) | 本报告新增前全仓 `git grep -F` 0 引用；不在 package scripts/CI；只读分析 locale legacy 文件。 | 一次性 i18n 分析工具；无构建影响，但旧 Vue 仍在运且 B4 尚未满足，建议随 B4 删除而非现在单删。 |
| [frontend-vue/scripts/_migrate.mjs](../frontend-vue/scripts/_migrate.mjs) 与 [_migrate_report.json](../frontend-vue/scripts/_migrate_report.json) | 仅彼此/生成关系；不在 package scripts/CI；脚本会改 locale 文件并写 report。 | 一次性迁移产物/工具；可能被 old frontend 维护者当手工入口，风险高于收益；随 B4 删除。 |
| [scripts/desktop_smoke.py](../scripts/desktop_smoke.py)、`check_endpoint_coverage.py`、`check_input_guard_parity.py` | 只有自身 usage/注释，无构建或 CI 调用；但它们分别是有文档的手工打包冒烟、旧端点统计、Go/Python 输入护栏检查。 | **不应删除**；是人工诊断工具，不是死代码。 |

另：[reports/comment-audit-summary.json](comment-audit-summary.json) 只被 PRD B0 提到可重新生成，未被构建/CI 引用；它属于 B0 卫生而非 B2–B7 删除前置，且当前 B1 清理仍需参考，保留。`vendor/` 是未跟踪本地残留（不计入跟踪文件），不纳入本次删除。

**建议验证命令（只用于未来确认候补，不在本审计中执行删除）**：

```powershell
# 检查候补是否仍无引入点（排除自身与本报告后应无输出）
git grep -n -F 'test_unified_mode' -- . ':(exclude)reports/legacy-retirement-readiness.md'
git grep -n -F '_analyze.mjs' -- . ':(exclude)reports/legacy-retirement-readiness.md' ':(exclude)frontend-vue/scripts/_analyze.mjs'
git grep -n -F '_migrate.mjs' -- . ':(exclude)reports/legacy-retirement-readiness.md' ':(exclude)frontend-vue/scripts/_migrate.mjs'
git grep -n -F '_migrate_report.json' -- . ':(exclude)reports/legacy-retirement-readiness.md' ':(exclude)frontend-vue/scripts/_migrate_report.json'
# 检查旧功能文件是否仍被 CI/package/deploy 引用（应保留）
git grep -n -F 'frontend-vue/electron' -- .github Makefile frontend-vue/package.json scripts deploy
git grep -n -F 'python-engine' -- .github Makefile scripts deploy docker-compose.integration.yml
git grep -n -F 'cmd/chiron' -- .github Makefile scripts deploy
# 审核工作树仅包含预期删除/新增
git diff --name-status
```

若未来批准删除上述候补，应在独立、可回滚 PR 中先运行这些引用检查；删除后仍需证明旧栈 CI（Go/Python/Vue）保持原状。**本轮不删除任何旧文件。**

## 9. “下一批可安全落地”建议与验收

**删除动作：无。** 当前没有满足 B2–B7 门禁的删除项；在没有 Rust 等价交付、数据迁移和切流证据前，不能用“B1 清理”或“只是删壳”绕过。

建议按以下优先级推进（非删除、可拆并行）：

| 顺序 | 工作包 | 验收方式 |
| --- | --- | --- |
| P0 | 冻结并收口并行 WIP（provider/Models/Profile/单实例增强），在干净 HEAD 上重跑现有 Rust 全量测试；不把未提交代码写成已完成。 | `git status` 记录基线；`cargo fmt/clippy/test/doc` 与 wasm check 全绿；对当前 HEAD 建可追溯测试报告。 |
| P0 | 修复现有 Web 已知缺陷并固化浏览器回归：Skills 跨页刷新、阿拉伯语字体；把 `f5699d3` 的真实 Chrome/Edge 流程改造成 CI 可重复入口。 | 当前 HEAD 干净 worktree 上 2 浏览器通过（至少页面/动作/跨页切换断言）；截屏/SHA/JSON/网络错误证据可复现；无 console.error/HTTP 错误。 |
| P1 | B2 交付与迁移预研并行：Windows 独立安装包/签名冒烟；旧数据只读导出/导入校验/回滚；更新与增量清单设计。 | 新桌面产物可在干净 Windows 机安装/启动；旧数据副本导入对账通过并可回滚；更新 N→N+1 与失败回退真机通过。先作为独立门禁，不覆盖旧发布。 |
| P1 | B5/B6 兼容性底座：522 条路由处置矩阵、Python 模块矩阵、固定旧数据/知识检索基线；Rust/旧栈双跑对比报告。 | 每条路由/模块有“保留/移植/退出”决策和 owner；对账无未解释缺口；迁移 dry-run 行数/哈希/权限/媒体数一致。 |
| P2 | 团队 Web staging + 两版本灰度和真实流量记录；只有稳定两版本并演练回滚后，才进入 B2→B3/B4 的删除 PR 队列。 | stage 上真实多用户/SSE/权限/重启；两版本流量/版本标识可见；回滚演练通过；旧路由访问日志支撑逐页零流量判断。 |

每批删除 PR 的统一前置（尚未满足）：对应能力已在 Rust 落地并有真实行为/浏览器/桌面验收；旧路径引用清零；契约、CI、脚本、部署、文档同步迁移；反代/数据回滚演练；独立 PR 可回滚且不打包进其它批次。B2 应先于 B3/B4 的“提前删除”，但 B5/B6 需按路由/模块切流，且任何批次都不应先删整个目录。

## 10. 审计边界与复现提示

- 本报告只新增 [reports/legacy-retirement-readiness.md](legacy-retirement-readiness.md)；未修改旧栈、Rust 代码、Cargo、CI、docs 或配置。
- 未运行任何构建/测试/浏览器/桌面自动化；任何“有测试源码”“历史报告通过”均不等于本报告重新执行通过。特别是 `cargo test --workspace` 的 1177 通过数字来自并行跟踪文档/报告，不是本次结果；当前 HEAD/WIP 未重新验证。
- 已有浏览器证据（`f5699d3`）与旧阻断（`e98cc1c`）均按时间点保留；读报告时应先核对 commit 与当前 HEAD/WIP。
- 统计命令可用 `git ls-files`、`git grep -n -F '<path/feature>' -- .`、`git show HEAD:docs/prd-gpui-kit-rewrite.md`（§11）；不要以当前正在重写的 PRD 或未提交说明作为唯一门禁来源。
