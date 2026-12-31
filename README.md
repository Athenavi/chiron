# Chiron

Chiron 是一个本地优先的 AI 工作台：桌面端与 Web 端共用一套 Rust/GPUI 界面，后端提供 Agent 运行时、工具与审批、MCP/CUA、工作区与 Git、知识库、媒体库、记忆、设备桥和管理能力。

本仓库当前的主开发线是 `gpui-kit` 分支。旧 Electron/Vue/Go/Python 栈仍保留在仓库中，尚未完成退役；当前状态**不等于**已经追平 `main`，差距见 [docs/overhand.md](docs/overhand.md)。

- 当前开发版本：`2.270101.2`
- 公开发布：<https://github.com/Athenavi/chiron/releases>
- 许可证：MIT（见 [LICENSE](LICENSE)）
- 安全政策：见 [SECURITY.md](SECURITY.md)

## 能力概览

- **Chat**：会话、消息、Markdown、附件上传/预览、工具调用与审批；审批决定持久化并支持恢复。
- **Agent**：工作区文件读写/搜索/编辑、shell、Python、后台作业、`web_fetch`、Git 读写、待办、MCP 工具与上下文预算；Profile 可约束模型与工具。
- **Workbench**：工作区文件树、搜索、新建/重命名/删除、Git 状态与 diff。
- **MCP / CUA**：管理员配置 stdio MCP 服务器并发现工具；随包分发真实 `cua-driver 0.73.7`，带固定 manifest 校验与本地单次同意；默认关闭。
- **设备桥**：远程模式下桌面以 DPAPI 保存身份，经一次性 ticket、WebSocket 提供文件与 CUA 能力；默认关闭。
- **知识库**：纯文本/Markdown 文档分块摄取、FTS/关键词与混合检索；不含 PDF/Office/向量/LLM 抽取。
- **媒体库**：文件夹、标签、移动/复制、属性、下载、只读分享（哈希 token、过期、撤销）；缩略图能力当前诚实返回 501。
- **Memory**：手动记忆 CRUD；自动抽取/候选审核/整理/导入导出/保留清理仅后端 API，尚无 UI。
- **管理 / 安全**：用户、审计、运行时设置（CAS）、设备、系统诊断/监控/服务接口；API Key、TOTP 2FA、本地免密 `local_bootstrap` 开关。
- **桌面壳**：单实例、更新检查/下载/校验/回滚、托盘与通知、全局热键、Quick Ask、应用图标。

## 架构

Rust workspace 位于 `rust/`（edition 2024，12 个 crate）：

| crate | 职责 |
| --- | --- |
| `chiron-desktop` | Windows 桌面壳、内嵌网关、更新宿主、托盘/通知/热键、设备客户端 |
| `chiron-ui` | GPUI 页面与 Shell；桌面与 wasm 共用 |
| `chiron-web` | wasm 入口与构建脚本 |
| `chiron-client` | 类型化客户端（HTTP 与 wasm 实现） |
| `chiron-gateway` | HTTP API、鉴权/RBAC、SSE、Agent 回合、审批、媒体/知识/记忆/管理路由 |
| `chiron-engine` | Provider、Agent 运行时、工具、工作区/Git、MCP 适配、CUA、上下文预算 |
| `chiron-store` | SQLite 迁移与仓储 |
| `chiron-server` | 独立服务端入口（网关 + 元数据/健康检查） |
| `chiron-cli` | `serve` / `migrate` / `health` / `settings` 等运维命令 |
| `chiron-update` | 签名更新清单、检查、下载、staging、delta 与回滚 |
| `chiron-platform` | 平台能力（全局热键、Windows Hello helper 等） |
| `chiron-contract` | 契约与 main parity 台账测试 |

关键目录：

- `contracts/`：旧栈契约与 `contracts/parity/*.json`（机器可校验的 main parity 台账）
- `scripts/`：构建、发布签名、校验、parity 检查与回归脚本
- `resources/cua-driver/`：随包分发的 CUA 驱动与固定 manifest
- `deploy/windows/`：NSIS 安装器脚本
- `rust/vendor/gpui_platform_web/`：Web 输入补丁（见 `PATCHES.md`）
- `frontend-vue/`、`python-engine/`、`bundled/`、`market/`：旧栈/随包内容，逐步退役

## 快速开始

要求：Windows x64、Rust 工具链 `1.100.1`、`wasm32-unknown-unknown` target；Web 构建另需 PowerShell。所有命令默认在 `rust/` 下执行。

```powershell
# 桌面端（本地模式，内嵌回环网关 + SQLite）
cargo run -p chiron-desktop

# 独立网关 / CLI
cargo run -p chiron-cli -- serve --data-dir <DIR> --bind 127.0.0.1:8080 --workspace <DIR> --web-dir crates/chiron-web/dist
cargo run -p chiron-cli -- health --url http://127.0.0.1:8080
cargo run -p chiron-cli -- migrate --data-dir <DIR>
```

Web 构建：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File crates\chiron-web\scripts\build-wasm.ps1 -BuildProfile release
```

数据根默认是 `%APPDATA%\Chiron\v2`，不导入旧 Electron 数据。可选环境变量：`CHIRON_CONFIG_PATH`、`CHIRON_DATA_DIR`；旧版 Provider/工作区等变量仅作显式兼容覆盖。

设备桥/CUA 默认关闭，需在远程模式显式开启：

```powershell
$env:CHIRON_DEVICE_FS = "1"   # 文件数据面
$env:CHIRON_CUA = "1"         # 本地 CUA（会要求可见交互桌面与单次同意）
```

## 测试与门禁

与 `.github/workflows/rust.yml` 一致：

```powershell
cd rust
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
$env:RUSTDOCFLAGS = "-D warnings"; cargo doc --workspace --no-deps; Remove-Item Env:\RUSTDOCFLAGS
cargo check -p chiron-web -p chiron-client --target wasm32-unknown-unknown
cd ..
python scripts/check_parity.py
```

当前发布提交上的验证结果与已知限制记录在 [reports/release-v2.270101.2.md](reports/release-v2.270101.2.md)。

## 发布

发布由 `scripts/` 下的本地等价流程或 `.github/workflows/desktop-rust-release.yml` 完成：构建 release 版 `chiron-desktop` 与 `chiron-update`、stage、自签（固定项目证书，私钥不入库）、NSIS 安装器、payload、delta、签名更新清单与 `SHA256SUMS.txt`，再上传 GitHub Release。更新器固定信任项目自签证书；自签在 Windows 上可能仍显示“发布者未知”。

## main 追平台账

`contracts/parity/*.json` 是逐项台账（HTTP、desktop IPC、Agent 工具、页面），由 `python scripts/check_parity.py` 校验结构与证据路径。当前差距、优先级和下一波计划统一写在 [docs/overhand.md](docs/overhand.md)。
