# Chiron V2.270101.2 发布说明（草稿）

> **状态：未发布，全部内容待验收后发布。** 审计基线：`gpui-kit` `6694c8e` + 11 个未提交修改（2026-12-31 18:45 Asia/Shanghai）；尚未 bump 版本、尚未打 `V2.270101.2` tag、尚未构建或签名安装包。
>
> 本文只写能从当前工作树代码/测试文件证实的改动；存在实现与测试文件不等于本轮全量测试已通过。未提交的改动标为【未提交，待验收后发布】。**本版不宣称已追平 `main`**：最近一次 parity 台账（`b40b285` 快照，含当时未提交项）699 条中 19 done / 110 partial / 570 pending（680 open），之后未重算。发布前请以 `reports/release-plan-2.270101.2.md` 完成门禁、版本升级与真机验收。

## 升级与兼容

- 仍为 Windows x64 每用户安装：默认安装到 `%LOCALAPPDATA%\Programs\Chiron Desktop`，数据根 `%APPDATA%\Chiron\v2`；旧 Electron 安装与旧数据不导入、不删除、不迁移。
- 沿用固定项目自签证书（SHA-256 `835fdb22…9efb9`）和 GitHub stable 更新源；更新清单的 `min_updater_version` 保持 `2.270101.1`，已装 V2.270101.1 的客户端可在公开发布后检查到本版。
- 自签证书在 Windows 仍可能出现“发布者未知”/SmartScreen 提示；更新器以固定证书和签名清单独立验签。

## 设备桥 / CUA

- **远程模式桌面启动**：按连接配置的 `remote` 模式构造真实 HTTP 客户端，启动时探测 `/v1/meta` 的服务器名、协议与契约版本；远程模式不启动内置网关/SQLite，也不回退本地。登录 token 用 DPAPI 按服务器 base URL 隔离保存，启动恢复，登出/401 清除（`chiron-desktop/src/main.rs`、`token_store.rs`、`chiron-client`）。
- **设备桥 v2（默认关闭，仅远程模式显式启用）**：设置 `CHIRON_DEVICE_FS=1` 可提供工作区文件只读 `fs.list/fs.read`，设置 `CHIRON_CUA=1` 可提供本地 CUA 执行；桌面以 DPAPI 保存按 audience 隔离的 Ed25519 设备身份，经一次性 ticket、WebSocket、心跳/重连、撤销与服务器交互。服务端提供 `/v1/devices/{id}/fs/list|fs/read|cua/list|cua/call` 与会话鉴权/归属校验（`chiron-server/src/device*.rs`、`chiron-desktop/src/device/**`；测试含真实进程内 server 端到端）。设备列表/撤销已接入 Admin 的 Devices 区；Settings 新增只读设备状态区（不展示 token/票据/私钥/本地路径）。
- **cua-driver 0.73.7 随包分发**：安装包含 `resources/cua-driver/` 下 6 个官方 win32-x64 文件（2 个 `.exe` helper、主 `.exe`、`.dll`、`.node`、头文件）及 manifest、README、LICENSE、Node 运行时 NOTICE，共 10 个文件；上一版 V2.270101.1 不包含。运行时先核对固定 `manifest.json`（4608 B，SHA-256 `7b6385a9…ec65e`）和逐文件 SHA-256，再允许启动驱动；缺失或被改即拒绝（`chiron-engine/src/cua/driver.rs`）。
- **CUA 本地同意**：桌面设备桥的生产弹窗只提供“本次允许（once）”，绑定调用 id、能力、参数哈希；拒绝、关闭、超时、无交互桌面均拒绝，不提供 session/permanent 选项。授权/审计记录不含原始参数或密钥（`chiron-desktop/src/cua_consent.rs`、`chiron-engine/src/cua/consent.rs`）。
- 上述能力目前只作为远程设备数据面；本地 Agent 注册表没有直接启用 CUA 工具入口。仍需真机验收弹窗、撤销、异常回收。

## Agent 工具

- **19 个静态工具接入 Agent 回合**（`chiron-engine/src/tools/**`、`workspace.rs`；`agent_tool_registry`）：
  - 工作区文件：`list_files`、`read_file`、`write_file`、`search_files`、`edit_file`。`search_files` 为有界字面搜索（默认忽略大小写，跳过二进制/链接/越界）；`edit_file` 要求唯一匹配、审批后写入，并保留 BOM/换行风格。
  - 命令与后台：`shell_exec`、`execute_python`（真实本机 Python 3，**不是沙箱**，审批文案会说明可访问文件/网络）、`run_in_background`、`job_output`、`job_list`、`job_kill`。
  - Git 与任务：`git_status`、`git_diff`、`git_log`、`git_commit`、`git_branch`、`git_restore`、`todo_write`。
  - `web_fetch`：http/https GET，带 SSRF 守卫、重定向/类型/大小/超时与取消限制。
- 审批：`shell_exec`、`execute_python`、`write_file`、`edit_file`、`run_in_background`、`job_kill`、`git_commit`、`git_branch`、`git_restore` 等写操作走 `ApprovalGate`；输出有上限，命令/后台作业在超时、取消、回合结束时清理整棵进程树。
- **MCP**：网关 `/v1/plugins/mcp` 支持管理员对 stdio MCP server 的增删改查、状态、健康检查与工具发现；Agent 以 `use_mcp` / 动态工具调用，按 server 的 enabled/disabled 工具与用户偏好装配，调用前经 Chat 审批（服务端强制每次调用审批），只保存环境变量引用名、不保存值。Plugins 页新增 MCP 管理区（列表/创建编辑/二次确认删除/健康检查/工具发现）。未提供 OAuth、安装/卸载或任意命令免审批入口。

## Chat / Workbench

- **Chat 附件**：Composer 可从桌面原生文件对话框或 Web 文件输入选择本地文件，逐个上传到 `/v1/sessions/{id}/attachments`，绑定到消息并随历史重载；单附件上限 512 KiB，文件名/类型/大小校验，失败不绑定，孤儿附件会清理。消息气泡可预览图片缩略图、文本/Markdown/JSON 真实内容（按需下载/重试）；MCP 调用与普通工具一样在 Chat 内走审批。证据：`chiron-client/src/attachments.rs`、`chiron-gateway/src/attachments.rs`、`chiron-store/src/attachments.rs`、`chiron-ui/src/shell/chat_attachment_picker.rs`、`chat_attachment_view.rs`。
- **Workbench**：工作区真实懒加载文件树、文本预览/编辑/保存（256 KiB 内）、新建文件/目录、重命名、二次确认永久删除、刷新与越界/符号链接/二进制保护；新增工作区字面搜索与只读 Git 标签（分支/状态、staged/unstaged diff），界面明确不提供 staging/commit/restore/branch 切换等 Git 写操作，也不提供终端或检查点。证据：`chiron-gateway/src/workspace.rs`、`chiron-ui/src/pages/workbench.rs` 及对应测试。

## 媒体库

- **Media 页内的媒体库管理**（`chiron-ui/src/pages/media_library.rs`，网关 `media_complete.rs`、store `media.rs`）：文件夹列表/创建/重命名/移动（含根目录）/删除空文件夹/级联删除二次确认；标签创建/重命名/删除并按标签/文件夹/文件名/类型过滤；资产移动/复制（`rename`/`fail`/`overwrite`，覆盖前单独确认）；属性（文件名、MIME、大小、SHA-256、文件夹、标签、时间）；只读分享（TTL 1 小时/1 天/7 天/30 天，token 与 URL 仅创建时显示一次，可撤销，公开读取）；真实下载与缩略图请求。缩略图网关返回不支持时页面如实显示，不伪造图片；桌面端下载目前提供复制文本/Base64，不声称弹出保存对话框。
- 【未提交，待验收后发布】`media_complete.rs` 修复：显式 `parentId: null`（移动到根目录）此前会被当成字段缺失而静默不移动；现在区分“缺失=保持原位”与“null=移到根”。对应 `media_library.rs` 测试调整在未提交改动中。

## Memory

- **后端记忆自动化 API（尚无 UI 入口，待验收后发布）**：新增 `/v1/memories/extract`（从最近用户消息按确定性规则抽取候选，非 LLM）、候选列表与 `accept`/`reject`、`/consolidate`（按作用域/标签/规范化内容 hash 合并重复）、`/export`、`/import`（校验/去重/原子导入）与 `/retention`、显式确认清理、来源查询；带存储迁移、归属/作用域校验和网关/存储测试（`chiron-gateway/src/memory_automation.rs`、`chiron-store/src/memory_automation.rs`、schema v22/v23）。Memory 页面仍只提供手动 CRUD、分页、种类/作用域筛选和关键词子串检索，**不提供**自动抽取/整理/导出/保留策略的界面入口、向量检索或跨用户共享。

## 知识库

- **Knowledge 页**：知识库列表/分页/创建/重命名/级联删除；文档列表/分页/关键词检索、新建与编辑（UTF-8 纯文本或 Markdown）、查看、删除；对已保存正文触发真实分块摄取（`POST /v1/knowledge/documents/{id}/ingest`），展示 job 状态/进度/错误、重试与分页 chunks；`POST /v1/knowledge/search` 的 `keyword` / `chunk` / `hybrid` 检索展示标题、chunk、片段、分数/排名、后端与偏移。证据：`chiron-ui/src/pages/knowledge.rs`、`chiron-gateway/src/knowledge_ingest.rs`、`chiron-client/src/knowledge.rs` 及测试。
- 未提供：PDF/Office 解析（仅接受 UTF-8 文本/Markdown/JSON，其他类型明确拒绝）、crawler、embedding/向量/语义检索、LLM 抽取、引用生成、权限分享/协作；页面不把这些按钮或能力伪装为已支持。

## Admin / Settings

- **2FA**：Profile/Login 支持 TOTP 设置、启用、停用、恢复码重新生成与登录第二因素；密钥加密存储，带重放防护、限流、恢复码一次性与 local-owner 隔离；未实现 Windows Hello。**用户 API Key**：Profile 内可列表/创建（scope 选择、一次性明文）与吊销；服务端只存哈希/显示片段，管理接口仅接受交互式会话，API Key 作为 Bearer 时权限按 scope∩角色收敛、吊销立即生效。
- **Admin**：在原有 Users 搜索/分页/角色修改与 Audit 分页审计基础上，新增 Devices 当前用户设备列表与二次确认撤销，以及 Settings 区对 10 个白名单运行时设置的按类型编辑：每次保存携带 `expectedRevision`（CAS），只以服务端返回的 effective/stored/default/source/requiresRestart/restartPending/revision 更新显示，角色写入成功后刷新 Audit。新增后端 `/v1/admin/system`、`/diagnostics(/summary)`、`/monitor/overview`、`/service`、`/database/status` 只读接口（管理 UI 尚未接入这些监控/诊断面板，页面只显示静态“尚未实现”说明，不渲染假图表）。
- **CLI**：`chiron-cli settings list/get/set` 通过已认证的 `/v1/admin/settings` 操作类型化运行时设置，token 只从文件/stdin 读入、不打印；`set` 要求 `--value` 与 `--expected-revision`（409 冲突安全失败）。
- **Settings**：`local_bootstrap` 安全区支持读取/开启/关闭并二次确认，携带 `expectedRevision` 的 CAS 更新，如实显示待重启状态，409 触发刷新；设备/CUA 只读状态区；远程连接设置（地址、启动探测、保存后提示重启生效）；更新区在桌面宿主注入时显示检查/确认/下载/安装/进度/错误分类/最近结果，网页或无宿主时明确显示“未接入更新服务”。运行配置数据根仍为 `%APPDATA%\Chiron\v2`。

## 安全修复与加固

- 本窗口未发现或声明任何公开 CVE 修复；以下是新增/加固的安全边界，均有对应实现与测试文件：
  - CUA：固定 manifest 自身哈希 + 逐文件 SHA-256 + 版本核对先行，任何不符不启动；桌面只授予单次、绑定参数哈希的授权，拒绝/超时/无交互桌面 fail-closed；参数原文不进入授权/审计记录。MCP：只接受环境变量引用名，服务端强制每次调用审批，工具白名单与错误脱敏。
  - API Key：高熵随机 token、库内只存哈希/片段、创建时一次性明文、会话专用管理、权限 scope∩角色且吊销立即生效；2FA：TOTP 重放拒绝、限流、恢复码一次性、密钥加密存储，本地免密登录与 2FA 互斥（启用 2FA 后 local bootstrap 禁止）。
  - 输入边界：附件 512 KiB/文件名/类型校验与失败不绑定；知识库摄取拒绝 PDF/Office/非 UTF-8 类型；`web_fetch` 私网/重定向/类型/大小/超时限制；工作区路径根约束、越界/符号链接逃逸拒绝；`edit_file` 唯一匹配与审批。

## 桌面壳与更新

- **托盘与原生通知**：独立 OS 线程运行托盘（品牌图标不可用时回退内置图标），轮询当前登录用户通知并经 Windows 原生通知投递，未读数同步到托盘；未登录不访问网关。**全局快捷键与 Quick Ask**：可配置“聚焦 Chat”和 Quick Ask 热键；Quick Ask 是独立置顶轻量弹窗，复用同一 `ChironClient`/登录态，复用或创建专用会话后发送与运行回合，Esc 关闭、Enter 提交；已知限制：主窗口“聚焦 Chat”只恢复/激活窗口并切页，不保证输入框焦点（`quick_ask.rs`）。
- **应用内更新宿主**：桌面启动时异步做一次静默检查（不阻塞窗口，不自动下载/安装）；Settings 中用户确认后由真实 `chiron-update` 服务下载、校验大小/SHA-256、解包 staging 并生成 apply plan；用户再次确认后才校验 plan 未变并启动 `chiron-updater`。`chiron-updater` 使用 `apply-plan` 等待退出、备份、替换、失败回滚并重启；不伪造替换成功。**真实发布源上的下载/安装/重启/健康回滚尚无端到端证据，首次真实 delta（2.270101.1→2.270101.2）也尚未生成/验收。**
- 新增欢迎/引导、启动中心、Schema 不匹配、404 页面并接入 Shell 的路由/命令面板；桌面 exe 与安装器带应用图标。

## 待验收后发布 / 已知限制

- **全部门槛尚未完成**：当前工作树有 11 个未提交文件；`gpui-kit` 自 V2.270101.1 后 11 个提交均未发布；最终提交的 `cargo test --workspace`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check`、`cargo doc --workspace --no-deps`（`RUSTDOCFLAGS=-D warnings`）、`cargo check -p chiron-web -p chiron-client --target wasm32-unknown-unknown` 与本报告生成时的测试结果均需重新跑并记录；`cargo test -p chiron-update --locked` 只是发布工作流额外跑的测试。
- **尚未验收的功能**：真实安装/首次启动/卸载；桌面托盘/通知/快捷键/Quick Ask 的窗口交互；远程模式 + 设备桥 + CUA 同意（默认关闭，需 `CHIRON_DEVICE_FS=1`/`CHIRON_CUA=1`）；应用内更新从检查到安装/回滚；`V2.270101.1→V2.270101.2` 的首次 delta 下载/应用与 full 回退。
- **本版不包含/未完成**：与 `main` 的完整功能追平（parity 台账仍有 680 项 open 快照）；多副本/PostgreSQL/设备 hub 多实例；邀请/注册/刷新等旧 auth 路由；浏览器嵌入/标签页；Windows Hello；Memory 自动化的 UI；知识库 PDF/Office/语义检索/LLM 抽取；MCP OAuth/安装生命周期；媒体库桌面保存对话框；管理端 Monitor/Diagnostics 等面板 UI。不要把这些描述为已交付。
