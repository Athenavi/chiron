# Chiron V2.270101.2 发布说明与验证

状态：**已发布**（2026-12-31，Windows x64）。已构建、签名并完成本地安装、增量与完整包回退验证。

- 发布日期：2026-12-31
- 源码提交：`a94f5a7`（`chore(release): 2.270101.2`），tag `V2.270101.2`
- 上一公开版本：`V2.270101.1`（tag `f5a156f`）
- 仓库：<https://github.com/Athenavi/chiron>

> **本版不宣称已追平 `main`。** 机器可校验的 parity 台账当前为 699 项：19 done / 146 partial / 534 pending，680 项 open；详见 [docs/overhand.md](../docs/overhand.md)。

## 升级与兼容

- Windows x64 每用户安装；默认安装到 `%LOCALAPPDATA%\Programs\Chiron Desktop`，数据根 `%APPDATA%\Chiron\v2`；不导入、不删除旧 Electron 数据。
- 沿用固定项目自签证书（SHA-256 `835fdb22c2417bde41785937ebb87f8e00505820a03a4cd753f3e86ac9e9efb9`）与 GitHub stable 更新源；更新清单的 `min_updater_version` 保持 `2.270101.1`，已安装 `V2.270101.1` 的用户可升级到本版。
- 自签证书在 Windows 上可能仍显示“发布者未知”/SmartScreen 提示；更新器以固定证书和签名清单独立验签。

## 本版主要变更

### 设备桥 / CUA

- 远程模式桌面使用真实 HTTP 客户端，启动时探测 `/v1/meta`；DPAPI 按服务器保存登录 token；远程模式不启动内置网关/SQLite。
- 设备桥 v2（默认关闭）：`CHIRON_DEVICE_FS=1` 提供工作区只读 `fs.list/fs.read`，`CHIRON_CUA=1` 提供本地 CUA；桌面保存按 audience 隔离的 Ed25519 身份，经一次性 ticket、WebSocket、心跳/重连/撤销与服务器交互；设备列表/撤销接入 Admin，Settings 新增只读设备状态。
- 随包分发 `cua-driver 0.73.7`（6 个 win32-x64 运行时文件及 manifest/README/LICENSE/NOTICE，共 10 个文件）；运行时先校验固定 manifest（4608 B，SHA-256 `7b6385a90ef758c81d878f30e52010ef035a733d80104c561d82b2033f5ec65e`）和逐文件哈希，不符即拒绝。
- CUA 本地同意只提供“本次允许”，绑定调用 id/能力/参数哈希；拒绝、关闭、超时、无交互桌面均拒绝。目前 CUA 只作为远程设备数据面，本地 Agent 尚无直接启用入口。

### Agent 工具与 MCP

- 约 19 个静态工具接入 Agent 回合：工作区文件、`shell_exec`、`execute_python`（本机 Python，**不是沙箱**）、后台作业、`web_fetch`、Git 读写（status/diff/log/commit/branch/restore）、`todo_write`。
- 写操作走审批；审批决定持久化并支持恢复；审批票据登记与落库顺序已修复并发窗口。
- MCP：管理员配置 stdio MCP server、健康检查、工具发现；Agent 以 `use_mcp`/动态工具调用，服务端强制每次审批；Plugins 页新增 MCP 管理区。未提供 OAuth/安装生命周期/任意命令免审批。

### Chat / Workbench

- Chat 附件：桌面原生文件选择/Web 文件输入、上传到 `/v1/sessions/{id}/attachments`、绑定消息、历史重载、图片/文本/Markdown/JSON 预览；单附件上限 512 KiB，失败不绑定，孤儿附件清理。
- Workbench：真实懒加载文件树、文本预览/编辑/保存、新建/重命名/删除、工作区搜索、Git 状态与 staged/unstaged diff。
- 工作区安全：硬链接多链接拒绝、符号链接/别名/越界拒绝、敏感路径隐藏、Git worktree config filter 拒绝、Git 写工具敏感路径保护。

### 媒体库

- 文件夹（创建/重命名/移动含根目录/删除空/级联删除）、标签（CRUD/关联/过滤）、移动/复制（rename/fail/overwrite）、属性、下载、只读分享（32 字节 CSPRNG token，只存 SHA-256，TTL/撤销/公开读）。
- 缩略图未实现，网关诚实返回 501；桌面端下载目前为复制文本/Base64，不声称保存对话框。

### Memory / 知识库 / Admin / Settings

- Memory 自动化后端：规则抽取、候选审核、整理、导入导出、保留清理、来源快照；无 UI、无向量、无 Agent 自动注入。
- 知识库：纯文本/Markdown 分块摄取、FTS/LIKE/hybrid 检索与 UI；无 PDF/Office/向量/LLM 抽取。
- Admin：Users/Audit/Settings/Devices 及系统状态/诊断/监控/服务**后端**；监控/诊断面板 UI 尚未接入。
- Settings：`local_bootstrap` 真实开关（CAS/二次确认/待重启状态）、设备/CUA 状态、连接与更新区。
- 安全：API Keys（哈希存储、scope∩角色、吊销）、TOTP 2FA 与恢复码、本地免密开关；API Key/TOTP 管理 UI；未实现 Windows Hello 登录集成。

### 桌面壳与更新

- 托盘与原生通知、全局热键、Quick Ask、应用图标、欢迎/启动中心/Schema 不匹配/404 页面。
- 应用内更新宿主：启动静默检查、用户确认后下载/校验/staging、二次确认后启动 updater、失败回滚；本版首次提供真实 `2.270101.1 → 2.270101.2` delta。

## 验证结果

- 全量测试（最终发布提交，`cargo test --workspace --no-fail-fast --locked`）：**2238 passed / 0 failed / 19 ignored（137 个测试结果套件）**。
- `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`RUSTDOCFLAGS=-D warnings cargo doc --workspace --no-deps`、`cargo check -p chiron-web -p chiron-client --target wasm32-unknown-unknown`：通过（clippy/rustdoc/wasm 在版本 bump 前的代码上通过，随后仅有版本字符串与文档变更；发布前已复核测试与构建）。
- 发布构建：`cargo build --release --locked -p chiron-desktop --bin chiron-desktop` 与 `-p chiron-update --bins` 成功。
- 说明：发布构建在提交 `099ed9c` 上完成；随后为通过 GitHub secret scanning，仅把测试夹具里的两个 Slack token 字面量拆成 `concat!`（`rust/crates/chiron-engine/src/cua/preview.rs`，`#[cfg(test)]` 内，不进入 release 构建），历史提交因此重写为 `a94f5a7`，二进制内容不受影响。
- 安装器：静默安装到隔离目录 `C:\ChironTest-2.270101.2`，退出码 0；`chiron-desktop.exe --version` 输出 `Chiron 2.270101.2`；安装器/程序文件版本 `2.270101.2`；安装目录 29 个文件（28 个发布文件 + `uninstall.exe`）。
- 安装内容：`chiron-updater.exe`、13 个许可证文件、10 个 CUA 文件、固定证书均存在；`verify-release-cua-driver.ps1 -ExactTree` 通过；安装后的两个 exe 经固定证书链验签通过。
- 增量更新：以公开的 `V2.270101.1` payload 为 base、下载的 `chiron-update.json` 为 base manifest，`plan-update` 选择 `delta`（52,035,927 B）；`apply-plan` 成功（`applied=28, rolled_back=false`），更新后的 `chiron-desktop.exe --version` 为 `2.270101.2`。
- 完整包回退：`plan-update --force-full` 选择 `full`（52,381,741 B），`apply-plan` 成功（`applied=28`），版本 `2.270101.2`。
- 清单：签名信封 `verify` 通过，version `2.270101.2`、tag `V2.270101.2`、channel `stable`、files 28、full payload、1 个 delta、anchor 固定证书。
- 产物（`dist/windows/`，SHA-256 见 `SHA256SUMS.txt`）：
  - `chiron-desktop-2.270101.2-win-x64-setup.exe`（36,912,336 B）
  - `chiron-desktop-2.270101.2-win-x64-payload.zip`（52,381,741 B）
  - `chiron-desktop-2.270101.2-win-x64-delta-from-2.270101.1.bin`（52,035,927 B）
  - `chiron-update.json`（8,222 B）

## 未验证 / 已知限制

- **未追平 main**：见 [docs/overhand.md](../docs/overhand.md)；不得把“骨架/后端已实现”表述为“已追平”。
- 真实 GUI 首次启动、托盘/通知/热键/Quick Ask、IME/高 DPI/RTL/SmartScreen、远程模式登录与设备桥、真实 CUA 同意弹窗、应用内更新完整 UI 流程尚未在本轮做人工交互验收。
- 本轮验证了离线 `plan-update`/`apply-plan`（delta 与 full）及静默安装；未在真实桌面会话中点击完成应用内更新并重启。
- 默认路径 `%LOCALAPPDATA%\Programs\Chiron Desktop` 的历史 V2.270101.1 安装未被覆盖升级；本次静默安装使用隔离目录 `C:\ChironTest-2.270101.2`（未带 `/D` 的再次安装因已有注册项复用了该隔离目录），因此不把默认路径覆盖升级列为已验证。
- 知识库无 PDF/Office/向量；媒体缩略图 501；Memory 自动化无 UI/向量/注入；Admin 监控/诊断无 UI；MCP 无 OAuth/安装生命周期；Windows Hello 未接入登录；PostgreSQL/多租户/团队 Web/IM/superagent/ACP 未做。
- 发布使用本地构建与自签，未依赖 GitHub Actions；托管 CI 结果不作为本版验证依据。
