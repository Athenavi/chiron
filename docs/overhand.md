# Chiron Rust/GPUI 重写交接

日期：2026-12-30 · 分支：`gpui-kit`

> 当前状态与验收以 [PRD](prd-gpui-kit-rewrite.md)（v1.2 重写稿）和 [DSH 执行跟踪](dsh-visual-redesign.md) 为准。本文件只保留接手必需的环境、入口、门禁与未完成项，不重复逐批 changelog。**第四波代码与全量 Rust 门禁已通过；最终 Chrome/Edge 新功能 E2E 与真实桌面验收尚未定稿**，以跟踪文档 §4.1/§6 与最新报告为准。

## 1. 接手基线

- **Rust 工作区**：10 个 crate：`chiron-contract`、`chiron-client`、`chiron-cli`、`chiron-desktop`、`chiron-engine`、`chiron-gateway`、`chiron-platform`、`chiron-store`、`chiron-ui`、`chiron-web`。`gpui-kit = "=1.2.0"`（[Cargo.toml](../rust/Cargo.toml)）、toolchain `1.100.1`、edition 2024、MIT。`chiron-core`、`chiron-acp`、`chiron-bench`、团队 `chiron-server` 尚未建立。
- **双端与后端**：桌面入口为 `chiron-desktop`（单实例 + SQLite + 仅回环内嵌网关 + 优雅关闭）；Web 为同一 `chiron-ui` 的 wasm，经同源 `HttpChironClient` 接入。当前桌面 UI 仍走回环 HTTP/SSE，进程内直连性能路径未实现；团队 PostgreSQL/Redis 部署未建立。
- **DSH 进度**：第三波已完成 AppFrame/Chat 的 DSH 视觉首版与 PageHost 16 槽（15 导航页 + Login，Chat 内建）的真实第一切片；第四波继续扩展页面能力（§4）。逐页缺口见 [跟踪文档](dsh-visual-redesign.md) §4.1，**第一切片不等于完整 parity**。
- **已定稿证据（第三波）**：全 workspace `1177 passed / 0 failed / 18 ignored`（77 suites），UI 379 passed；`ca7f142`/`f5699d3` 修复 wasm 时钟后，Chrome 153/Edge 159 在 `f5699d3` 各 16/16 页、9/9 动作通过，证据见 [DSH 浏览器验收报告](../reports/dsh-visual-e2e.md)。这些数字**不是第四波结果**。
- **第四波状态**：代码与 Rust 门禁已收口：全 workspace **1249 passed / 0 failed / 17 ignored（81 个测试结果套件）**，UI **410 passed**；fmt、全 workspace clippy、rustdoc、client+web wasm 全部通过。第四波最终 Chrome/Edge E2E 与真实桌面验收仍待完成。M1/M2 均未出口，性能基线未冻结。
- **旧栈**：Electron/Vue/Go/Python/PageIndex/desktop-local/Alembic 仍在仓库；B1 仅部分文档引用清理，B2–B6 未达 [PRD](prd-gpui-kit-rewrite.md) §11 门禁，**未删除**。PRD 已完成重写精简。
- **配置审计与生产设计（2026-12-30）**：6 条配置审计汇总见 [config-audit/README.md](../reports/config-audit/README.md)（发现环境变量静默失效、Provider 两套来源、密钥仅 env、`settings` 表无类型等 P0）；生产首发设计见 [远程连接与 CUA](../reports/production-remote-cua-design.md) 和 [发布与增量更新](../reports/production-release-update-design.md)。这些是审计/设计结论，实施尚未开始；配置统一与云端/CUA/更新链是 `V2.270101.1` 的待办。

## 2. 环境、启动与关键路径

- Windows + PowerShell；Rust 固定 `1.100.1`；wasm target `wasm32-unknown-unknown`；`rg` 不可用。首次编译下载依赖较慢，target 可达数 GB；多 agent 并行 Cargo 会排队。
- 桌面环境变量：`CHIRON_DATA_DIR`、`CHIRON_CONFIG_PATH`、`CHIRON_WORKSPACE_ROOT`；`CHIRON_REQUEST_TIMEOUT_SECS` 默认 30s（小于网关回合默认 300s，长回合须调大）；Provider 读取 `CHIRON_OPENAI_API_KEY`/`CHIRON_OPENAI_MODEL`/可选 `CHIRON_OPENAI_BASE_URL` 与连接/响应/空闲超时变量。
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

- **桌面/CUA**：真实窗口截图、点击、IME、高 DPI、RTL 与托盘/快捷键/通知/DPAPI/Windows Hello/自动更新/安装器未验收；CUA 访问授权曾超时，仍是阻塞项。
- **第四波验收**：最终 Chrome/Edge 新功能 E2E 与桌面验收未定稿。`f5699d3` 报告的 Skills 缓存问题已有第四波修复，待 E2E 复验；阿拉伯语缺字、重复 local bootstrap、Chrome logout 的 CDP abort 遥测仍待复核。Firefox/Safari、`ar` RTL 未测。
- **引擎/产品链路**：仅受限工作区 `list_files`/`read_file`/`write_file` 工具，无 shell/Git/网络；真实外部 LLM 仅用本地 stub 测试；Token 用量不持久化；待审批中刷新/重启恢复、并行工具、审批超时/重试、断流恢复仍缺；Chat 附件未接入。
- **页面/平台**：Workbench 仍为只读文件树/预览，Admin 仍以 Users/Audit 为主；完整 parity、团队 `chiron-server`/PostgreSQL、`chiron-acp`、`chiron-cli import-legacy` 未完成；Windows 真机能力未验收。
- **安全**：登录失败限流仅进程内/每 `AppState`；令牌轮换、2FA/TOTP、Windows Hello、KMS 信封加密、完整团队 RBAC/邀请等未落地；bcrypt 升级为尽力写回。Provider 管理当前由 `admin:write` 控制，多租户前需平台 owner 闸门/审计；密钥只存环境变量名，尚无 UI 录入密钥/加密存储/密钥池/轮换；设置口令后回环 local owner bootstrap 仍可用，CLI 尚未消费 `CHIRON_GATEWAY_LOCAL_BOOTSTRAP` 来禁用。详见 [PRD](prd-gpui-kit-rewrite.md) §10。
- **工程状态**：M1/M2 未出口；性能 10× 基线未测；D-2（gpui-fast A/B）、D-5（团队 Web 过渡）待拍板；高层生产决定已给（Windows 单机桌面、直接切 main、版本 `V2.270101.1`、自签名、仅 GitHub Release 更新、cloud/设备桥/CUA 为产品功能），细节设计推进中，远程后端与 CUA 授权粒度待确认；旧栈 B2–B6 未删除（§11 门禁）。

## 5. 下一步（按优先级）

1. **第四波基线收尾**：代码、跟踪文档与全量门禁已齐，剩余是最终 Chrome/Edge 新功能 E2E 与提交收口；随后转入生产版 `V2.270101.1` 的配置统一、云端/设备桥/CUA、安装与增量更新工作。
2. **浏览器 E2E 复验**：Chrome/Edge 覆盖第四波八类页面动作（Agents 同步运行、Profile、Notifications、Plugins 工具启停、Models 多 Provider、Media、Chat Markdown、Market→Skills），保存截图/JSON；对 `f5699d3` 的遗留观察逐项复测。
3. **桌面验收**：取得 CUA/人工授权后做真实窗口截图、点击、IME/高 DPI/RTL；在无授权前保持“未验收”标记。真机能力清单见 PRD §7.7。
4. **补齐缺口**：按跟踪文档 §4.1 推进各页 parity；再处理审批恢复/并行工具/断流、附件、真实外部 LLM、团队 Postgres/完整 RBAC/2FA/KMS、安装器/更新链。M1/M2 出口要求见 PRD §12。
5. **旧栈退役**：B2–B6 只能在 [PRD](prd-gpui-kit-rewrite.md) §11 的替代、灰度、回滚与 CI 门禁全部满足后分批删除；当前保持保留。

6. **配置重构与生产版**：先按 [config-audit/README.md](../reports/config-audit/README.md) 实施 P0/P1（统一有效配置、移除静默 env、类型化设置 API、DPAPI/KMS 凭据引用、客户端限额与超时对齐），再依据 [远程/CUA](../reports/production-remote-cua-design.md) 与 [发布/增量更新](../reports/production-release-update-design.md) 落地 `V2.270101.1`；远程后端等决定仍需用户确认。
