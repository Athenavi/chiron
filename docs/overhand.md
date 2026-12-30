# Chiron Rust/GPUI 重写交接

日期：2026-12-30（更新 2026-12-31） · 分支：`gpui-kit`

> 当前状态与验收以 [PRD](prd-gpui-kit-rewrite.md)（v1.2 重写稿）和 [DSH 执行跟踪](dsh-visual-redesign.md) 为准。本文件只保留接手必需的环境、入口、门禁与未完成项，不重复逐批 changelog。**server/release 第一切片集成后全 workspace 门禁：1361 passed / 0 failed / 17 ignored（91 个结果套件；UI 424）；第四波 Chrome/Edge E2E 已入库，两个 bug 已在 `0b67c2a` 真实复验通过；真实桌面窗口验收仍待 CUA 授权**。以跟踪文档 §4.1/§6 与最新报告为准。

## 1. 接手基线

- **Rust 工作区**：12 个 crate：`chiron-contract`、`chiron-client`、`chiron-cli`、`chiron-desktop`、`chiron-engine`、`chiron-gateway`、`chiron-platform`、`chiron-server`、`chiron-store`、`chiron-ui`、`chiron-update`、`chiron-web`。workspace 版本 `2.270101.1`；`gpui-kit = "=1.2.0"`（[Cargo.toml](../rust/Cargo.toml)）、toolchain `1.100.1`、edition 2024、MIT。`chiron-core`、`chiron-acp`、`chiron-bench` 尚未建立；`chiron-server` 仅第一切片（SQLite；设备桥/CUA/多租户/PostgreSQL 未做）。
- **双端与后端**：桌面入口为 `chiron-desktop`（单实例 + SQLite + 仅回环内嵌网关 + 优雅关闭）；Web 为同一 `chiron-ui` 的 wasm，经同源 `HttpChironClient` 接入。当前桌面 UI 仍走回环 HTTP/SSE，进程内直连性能路径未实现；团队 PostgreSQL/Redis 部署未建立。
- **DSH 进度**：第三波已完成 AppFrame/Chat 的 DSH 视觉首版与 PageHost 16 槽（15 导航页 + Login，Chat 内建）的真实第一切片；第四波继续扩展页面能力（§4）。逐页缺口见 [跟踪文档](dsh-visual-redesign.md) §4.1，**第一切片不等于完整 parity**。
- **已定稿证据（第三波）**：全 workspace `1177 passed / 0 failed / 18 ignored`（77 suites），UI 379 passed；`ca7f142`/`f5699d3` 修复 wasm 时钟后，Chrome 153/Edge 159 在 `f5699d3` 各 16/16 页、9/9 动作通过，证据见 [DSH 浏览器验收报告](../reports/dsh-visual-e2e.md)。这些数字**不是第四波结果**。
- **配置统一第一波（2026-12-31）**：类型化运行时设置/管理 API（10 键、RBAC、审计、CAS、热更新/重启边界）、CLI `--config`、网关 Provider/Agent 去 env 依赖、桌面 config v2/DPAPI 回退/启动日志、客户端 endpoint+transport policy/SSE 退避/安全 HTTP 默认值、UI 偏好持久化与 E2E bug 修复均已落盘。全 workspace **1319 passed / 0 failed / 17 ignored（83 个测试结果套件）**，UI **423 passed**；fmt/clippy/rustdoc/client+web wasm 全通过。第四波 E2E（`5d8c655`）基线页各 16/16、技术动作 90/90，功能断言 64通过/4失败/8未覆盖；2 个 bug 已在 `0b67c2a` 真实 Chrome/Edge 复验通过（各 16/16 页、18/18 技术期望、10/10 功能断言；0 console/JS/HTTP/401 错误）[第四波 E2E](../reports/dsh-visual-e2e-fourth-wave.md) / [修复复验](../reports/dsh-visual-e2e-fourth-wave-fixes.md)。真实桌面窗口/IME 仍待验收。M1/M2 未出口，性能基线未冻结。
- **Rust 服务端/发布基础第一切片（2026-12-31）**：新增 `chiron-server`（22 tests：`/v1/meta`、`/v1/client/config`、健康检查、`init-admin`、共享 gateway API；无默认管理员/local bootstrap，设备桥/CUA 501）与 `chiron-update`（18 tests：签名清单/固定自签指纹、GitHub stable 检查、下载 SHA-256、离线 apply/回滚）。workspace 版本 `2.270101.1`；新数据根 `%APPDATA%\Chiron\v2`、不读旧 Electron 数据；自签 RSA-3072 证书公钥/指纹入库、私钥仅在仓库外；NSIS 安装器、草稿 Release workflow（旧 V2 tag 收窄）、34 个新依赖及 NSIS/pe-sign 许可原文与打包校验已通过本地 dry-run。合并后全 workspace **1361 passed / 0 failed / 17 ignored（91 个结果套件）**，UI **424 passed**；fmt/clippy/rustdoc/client+web wasm 全通过（[发布 P0+P1](../reports/production-release-update-p0-p1.md)、[许可证审查](../reports/production-release-licenses.md)）。未完成：桌面更新 UI/调用与启动检查、delta 生成/应用、健康回滚验收、cloud/设备桥/CUA、真实 tag/Release/安装/升级/回滚与 Secrets。
- **V2.270101.1 已发布并验证安装（2026-12-31）**：公开 latest Release <https://github.com/Athenavi/chiron/releases/tag/V2.270101.1>，tag 指向源码 `f5a156f`。本地产物构建、自签、仓外私钥签名、固定证书验签、NSIS 安装包、payload、签名更新清单与 SHA256SUMS 已生成并上传；从 Release 重新下载三资产哈希/签名均通过，静默安装退出 0，安装版 `Chiron 2.270101.1`，旧 Electron 安装/旧数据未变。GitHub Actions 排队约 47 分钟未获 runner，release run 已取消，未宣称 CI 绿；证据见 [发布验证记录](../reports/release-v2.270101.1-verification.md)。**cloud/设备桥/CUA、应用内更新 UI、真机窗口验收仍未完成；当前发布仅为 Rust 桌面基线发布**。
- **main parity 判定（2026-12-31）**：[main 与 gpui-kit 功能差距分析](../reports/main-parity-gap-analysis.md) 确认旧栈 522 条 HTTP 路由/65 个 desktop IPC 与 Rust 52 条路由声明/15 页第一切片之间存在大量产品面缺口（引擎仅 3 工具、Workbench/2FA/托盘/Quick Ask/知识索引/MCP/Admin 分区等）。**当前不满足切换 main 的基础要求**；优先 P0-A（更新 UI、remote+CUA、托盘/通知）、P0-B（Agent 工具/MCP/审批/上下文）、P0-C（Workbench/Chat parity）。
- **旧栈**：Electron/Vue/Go/Python/PageIndex/desktop-local/Alembic 仍在仓库；B1 仅部分文档引用清理，B2–B6 未达 [PRD](prd-gpui-kit-rewrite.md) §11 门禁，**未删除**。PRD 已完成重写精简。
- **配置审计与生产决定**：6 条审计见 [config-audit/README.md](../reports/config-audit/README.md)；远程/CUA 与发布设计见 [远程连接与 CUA](../reports/production-remote-cua-design.md)、[发布与增量更新](../reports/production-release-update-design.md)。用户已定：首版 Windows 单机桌面、直接切 main、版本 `V2.270101.1`；远程后端采用**新建 Rust `chiron-server`**；自签证书由项目生成并固定信任，仅 GitHub Release 更新、启动检查+用户确认+增量/差异更新；新数据根、不导入旧 Electron 数据、不强制 WinVerifyTrust。server/release 第一切片已实施；Remote/CUA 运行时、桌面更新 UI/delta 与真机安装验收尚未实现。

## 2. 环境、启动与关键路径

- Windows + PowerShell；Rust 固定 `1.100.1`；wasm target `wasm32-unknown-unknown`；`rg` 不可用。首次编译下载依赖较慢，target 可达数 GB；多 agent 并行 Cargo 会排队。
- 桌面配置：正常使用 **0 个必需自定义 env**；仍可选 bootstrap `CHIRON_CONFIG_PATH`/`CHIRON_DATA_DIR`。旧的 `CHIRON_REQUEST_TIMEOUT_SECS`、`CHIRON_OPENAI_*` 超时/模型/地址、workspace、market/media 等仅作为显式 legacy override（逐项警告、不自动写回）；`CHIRON_OPENAI_API_KEY` 仅在明确配置 DPAPI `credential_ref` 时用于首次导入。桌面配置 schema v2 承载 connection/startup/logging/provider_fallback/workspace/deployment；默认数据根已改为 `%APPDATA%\Chiron\v2`，`chiron-desktop --version` 输出 `Chiron 2.270101.1`。CLI/服务端设置见 `reports/config-audit/README.md`。
- Provider 现状：Models 页已支持部署级多 Provider 注册表与默认 Provider 切换，旧 `CHIRON_OPENAI_*` 环境变量 Provider 作为回退（细节以 §4.1/最新报告为准）。

### 启动与命令速查（`rust/` 下）

```powershell
cargo run -p chiron-desktop
powershell -NoProfile -ExecutionPolicy Bypass -File crates\chiron-web\scripts\build-wasm.ps1 -BuildProfile release
cargo run -p chiron-cli -- serve --data-dir <DIR> --bind 127.0.0.1:8080 --workspace <DIR> --web-dir crates/chiron-web/dist
cargo run -p chiron-cli -- health --url http://127.0.0.1:8080
cargo run -p chiron-cli -- migrate --data-dir <DIR>
```

- `serve` 默认只绑回环；非回环须显式 `--allow-non-loopback`。`--workspace` 可选，未给时 agent 没有工具；`--web-dir` 指向构建产物 `dist/`。
- CLI 目前只有 `serve`/`migrate`/`health`；没有 `start`/`stop`/`status`/`import-legacy`。

### 关键路径

- 桌面：`rust/crates/chiron-desktop/src/{main.rs,runtime.rs,ui_runtime.rs,config.rs,agent.rs}`。
- 网关/存储：`rust/crates/chiron-gateway/src/{router.rs,auth.rs,rbac.rs,events.rs,agent.rs,models.rs,provider_registry.rs,login_rate_limit.rs}`；`rust/crates/chiron-store/src/{migrations.rs,store.rs,models.rs,schema_v14.sql}`。
- 客户端/引擎：`rust/crates/chiron-client/src/{client.rs,http.rs,wasm.rs,protocol.rs}`；`rust/crates/chiron-engine/src/{runtime.rs,provider.rs,openai.rs,tool.rs,workspace.rs,approval.rs}`。
- UI/Web：`rust/crates/chiron-ui/src/{chat.rs,dsh_tokens.rs,dsh_theme.rs,i18n.rs}`、`shell/{layout.rs,sidebar.rs,page_host.rs,chat_view.rs,chat_markdown.rs,composer.rs,pages.rs}`、`pages/*`；`rust/crates/chiron-web/src/lib.rs` 与 `rust/crates/chiron-web/scripts/build-wasm.ps1`。
- 契约/运维：`contracts/*.json`、`scripts/extract_contracts.py`；`rust/crates/chiron-cli/src/{main.rs,args.rs,server.rs,migrate.rs,health.rs,web.rs,provider.rs}`。
- 输入补丁：`rust/vendor/gpui_platform_web/`（[PATCHES.md](../rust/vendor/gpui_platform_web/PATCHES.md)）；只适用于 `gpui_platform_web 0.3.0`，升级 gpui/gpui-kit 须评估上游、重跑 [浏览器回归](../reports/browser-e2e-input-fix.md) 并考虑移除 vendor。

## 3. 验证命令（当前真实门禁）

`rust/` 下（与 [rust.yml](../.github/workflows/rust.yml) 一致）：

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
$env:RUSTDOCFLAGS = "-D warnings"; cargo doc --workspace --no-deps
cargo check -p chiron-web -p chiron-client --target wasm32-unknown-unknown
cargo test --manifest-path vendor/gpui_platform_web/Cargo.toml --target-dir target   # 本地补丁回归，非 CI 步骤
```

仓库根（旧栈仍在时）：

```powershell
python scripts/extract_contracts.py --check
python scripts/check_ci_gates.py
go build -mod=mod ./...   # 根 vendor/ 未入库，勿提交；B5 删除 Go 后移除
```

- 第四波已按以上 Rust 门禁全量复跑并通过（见 §1）；旧栈相关问题仍按 PRD §11 门禁处理；最新结果以测试记录/报告为准。契约/路由改动后须同步 `contracts/`、Rust 常量和契约测试。
- 性能基线尚未冻结（M1 出口阻塞）；`reports/perf-baseline-template.md` 是起点，不以单测代替性能验收。

## 4. 当前能力与已知缺口

**第四波已确认能力类别（不等于完整页面 parity，具体以跟踪文档 §4.1/§6 与最新报告为准）**

- Agents：同步运行；Profile：改名/改密并与 Shell 同步；Notifications：删除/清空；Plugins：工具启停；Models：多 Provider/默认切换；Media：文件上传/图片预览；Chat：会话管理与 Markdown（raw HTML 禁用、不请求远程图片、代码高亮暂关）；Market 安装后使 Skills 缓存失效/刷新。
- 启动可靠性：残留单实例锁只在可证明持有者死亡/PID 复用/无持有者时自动清删重试，活锁不抢。
- 第三波其余真实第一切片（Home、Settings、Billing、Knowledge、Memory、Skills、Agents、Plugins、Market、Media、Notifications、Admin、Workbench、Login 等）仍在；各页限制见跟踪文档 §4.1，不得用第一切片替代 parity。

**已知缺口/阻塞（未确认修复前不得写成完成）**

- **桌面/CUA**：真实窗口截图、点击、IME、高 DPI、RTL 与托盘/快捷键/通知/Windows Hello 未验收；CUA 访问授权曾超时，仍是阻塞项。DPAPI 已用于桌面 provider_fallback/secret 原语，token 持久化未接；安装器与更新基础已构建并本地 dry-run，但桌面 app 尚未调用更新器，也无真机安装/升级/回滚验收。
- **第四波验收**：Chrome/Edge E2E 已在 `5d8c655` 完成（各 16/16 基线页、90/90 技术动作；功能 32通过/2失败/4未覆盖每浏览器）。Skills 缓存修复已复验通过；两个新 bug（Agents 新建会话未刷新 Chat 列表、暗色 Markdown 表格不可读）已在 `0b67c2a` 真实 Chrome/Edge 复验通过（各 16/16 页、18/18 技术期望、10/10 功能断言，0 console/JS/HTTP/401 错误）。阿拉伯语缺字、重复 local bootstrap、Chrome logout 的 CDP abort 遥测仍存在；Firefox/Safari、`ar` RTL 未测。
- **引擎/产品链路**：仅受限工作区 `list_files`/`read_file`/`write_file` 工具，无 shell/Git/网络；真实外部 LLM 仅用本地 stub 测试；Token 用量不持久化；待审批中刷新/重启恢复、并行工具、审批超时/重试、断流恢复仍缺；Chat 附件未接入。
- **页面/平台**：Workbench 仍为只读文件树/预览，Admin 仍以 Users/Audit 为主；完整 parity、`chiron-acp`、`chiron-cli import-legacy` 未完成；Windows 真机能力未验收。`chiron-server` 第一切片已落（SQLite/`init-admin`/meta/client-config/共享 API），但设备桥 WS/CUA、PostgreSQL、多租户/RBAC/邀请/管理 UI/Web UI 尚未实现。
- **安全**：登录失败限流仅进程内/每 `AppState`；令牌轮换、2FA/TOTP、Windows Hello、KMS 信封加密、完整团队 RBAC/邀请等未落地；bcrypt 升级为尽力写回。Provider 注册表仍以 `apiKeyEnv` 引用环境变量，桌面 provider_fallback 已有 DPAPI `credential_ref`；token 仍仅在内存，无 DPAPI 持久化；Runtime settings 为部署全局、无 tenant 维，管理 API 由 `admin:write` 控制，多租户前需收窄/审计。本地 owner bootstrap 默认开，可通过写入 `local_bootstrap` 运行时设置或 legacy env 关闭；桌面 UI 尚未暴露该开关。发布自签证书公钥/指纹入库，私钥仅在仓库外；许可 bundle 已入 NSIS/payload，但 `cms`/`asn1-rs-impl` 许可原文、NSIS 版本固定与全量依赖审计仍待法务/发布确认。详见 [PRD](prd-gpui-kit-rewrite.md) §10。
- **工程状态**：M1/M2 未出口；性能 10× 基线未测；D-2（gpui-fast A/B）、D-5（团队 Web 过渡）待拍板；生产决定：Windows 单机桌面、直接切 main、`V2.270101.1`、新 Rust `chiron-server` 作为远程后端、cloud/设备桥/内置 cua-driver 用户授权、新数据根、自签证书固定信任、仅 GitHub Release 更新与差异更新。server/release 第一切片已落盘；桌面更新 UI/调用、delta、cloud 设备桥/CUA、真实 Release/安装/升级/回滚与 Secrets 仍待做；CUA 授权粒度等细节待确认。旧栈 B2–B6 未删除（§11 门禁）。

## 5. 下一步（按优先级）

1. **生产基础检查点**：server/release 第一切片已合并并通过全量门禁；提交检查点后，对版本/About/新数据根/permission/许可文件做真实安装与浏览器回归。
2. **远程/CUA 生产化**：在 `chiron-server` 第一切片上实现 v2 ticket/WS 设备桥、Ed25519 身份/证明、桌面 cloud 模式与 DPAPI token、内置 cua-driver 的 MCP/用户同意/拒绝及离线/隔离语义；按 [远程/CUA 设计](../reports/production-remote-cua-design.md) 分阶段验收。
3. **更新闭环**：接入桌面启动检查/用户确认 UI/updater 调用、健康确认失败自动回滚与结果 UI；实现 `chrdelta-v1` 生成/应用；配置 release Environment/Secrets（用户操作）、构建草稿 Release 并在干净 Windows VM 验收安装/升级/回滚/卸载、旧发布链停用。
4. **桌面验收**：取得 CUA/人工授权后做真实窗口截图、点击、IME/高 DPI/RTL；无授权前保持“未验收”。真机能力清单见 PRD §7.7。
5. **补齐剩余缺口**：按跟踪文档 §4.1 推进各页 parity；再处理网关 Provider registry 的 DPAPI/KMS `credential_ref`、token 持久化、审批恢复/并行工具/断流、附件、真实外部 LLM、团队 Postgres/完整 RBAC/2FA/KMS。
6. **旧栈退役**：B2–B6 只能在 [PRD](prd-gpui-kit-rewrite.md) §11 的替代、灰度、回滚与 CI 门禁全部满足后分批删除；当前保持保留。
