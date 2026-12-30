# Chiron 生产发布与更新 P0+P1 实现报告

- 日期：2026-12-31（Asia/Shanghai）
- 仓库 / 分支：`D:\desket\compare\chiron` / `gpui-kit`；起始 `HEAD = bd7c262`
- 范围：按 [production-release-update-design.md](production-release-update-design.md) 实现 P0+P1。未 commit/checkout/stash/push，未推 tag，未创建真实 GitHub Release，未做真机安装，未启动桌面窗口/CUA。
- 并行状态：工作区同时包含 remote-cua-design 的 `rust/crates/chiron-server/` 第一切片及其 `rust/Cargo.toml`/`Cargo.lock` 版本改动；本实现保留该成员，未回退。当前 `Cargo.toml` 同时包含 `chiron-server` 与 `chiron-update` 成员，workspace 版本为 `2.270101.1`。

## 1. 已实现内容

### 1.1 版本与构建身份

- workspace 从 `0.1.0` bump 到 `2.270101.1`（[rust/Cargo.toml](../rust/Cargo.toml)）；10 个既有 crate 均继承 workspace 版本。
- 新增 [crates/chiron-desktop/build.rs](../rust/crates/chiron-desktop/build.rs) 和 [crates/chiron-update/build.rs](../rust/crates/chiron-update/build.rs)，在编译时生成 Windows `VERSIONINFO`：
  - 字符串 `FileVersion` / `ProductVersion` = `2.270101.1`
  - 数值 `FILEVERSION` / `PRODUCTVERSION` = `2,27,101,1`（即显示为 `2.27.101.1`；`270101 > 65535`，不能直接写四个 16 位字段）
- [chiron-update/src/version.rs](../rust/crates/chiron-update/src/version.rs) 提供并测试 `windows_file_version` / `windows_file_version_text`；仅接受 `major.YYMMDD.seq` 且日期/边界合法，`--version` 工具和构建脚本使用同一规则。
- `chiron-desktop --version` 不启动网关/窗口，输出 `Chiron 2.270101.1`（[main.rs](../rust/crates/chiron-desktop/src/main.rs) 的 `handle_version_flag`）。
- `chiron-cli` 原本已通过 `env!("CARGO_PKG_VERSION")` 暴露版本，随 workspace bump 生效。
- UI 在 [chiron-ui/src/lib.rs](../rust/crates/chiron-ui/src/lib.rs) 暴露 `VERSION`；[Settings 页](../rust/crates/chiron-ui/src/pages/settings.rs) 新增 About/Version 区块（中/英/阿三语），显示 `V2.270101.1`。Web/wasm 与 native 共用该常量。

### 1.2 新用户数据根

- [chiron-desktop/src/config.rs](../rust/crates/chiron-desktop/src/config.rs) 新增 `APP_DATA_DIR_VERSION = "v2"`，默认 config path 改为 `%APPDATA%\Chiron\v2\config.json`（HOME fallback 同样带 `Chiron\v2`）。
- 数据仍由 config 父目录派生（SQLite `chiron.db`、single-instance lock、logs 等随之落入 `v2`）；`CHIRON_CONFIG_PATH` / `CHIRON_DATA_DIR` 仍为 bootstrap override，没有新增环境变量。
- 旧 Electron 的 `%APPDATA%\Chiron`、`%APPDATA%\Chiron\local` 不会被读取、迁移、删除或修改；安装脚本/NSIS 只安装新目录 `%LOCALAPPDATA%\Programs\Chiron Desktop`。
- `config.rs` 单测已更新为断言新路径、数据根与“新旧 config 路径不同”。

### 1.3 证书、签名与验签

- 生产自签证书已生成（私钥留在仓库外）：RSA-3072、SHA-256、Code Signing EKU、KeyUsage 仅 DigitalSignature、Subject `CN=Chiron Release Signing, O=Athenavi`、有效期 5 年（2026-12-31 → 2031-12-31）。
- 已提交的公开物：
  - [chiron-release-codesign.cer](../rust/crates/chiron-update/trust/chiron-release-codesign.cer)（1084 字节 DER）
  - 指纹：`835fdb22c2417bde41785937ebb87f8e00505820a03a4cd753f3e86ac9e9efb9`（[chiron-release-codesign.sha256](../rust/crates/chiron-update/trust/chiron-release-codesign.sha256)）
- 私钥物料（**不在仓库中**）：`C:\Users\athenavi\.chiron\codesign\chiron-release\chiron-release-signing.pfx` 与同目录 `chiron-release-signing.password`；README 在同目录。已将两文件 ACL 限制为当前用户；不得提交/贴出。
- 新增脚本：
  - [scripts/new-release-cert.ps1](../scripts/new-release-cert.ps1)：在仓库外生成生产证书/PFX/密码文件，拒绝把私钥输出到仓库；导出公开 `.cer`，打印指纹但不打印密码。
  - [scripts/sign-release-windows.ps1](../scripts/sign-release-windows.ps1)：读取 PFX（路径/base64）与密码（文件/环境），临时导入 CurrentUser\My，按证书 thumbprint 调用 `signtool sign /fd sha256 /tr ... /td sha256 /sha1`，结束清理证书与临时 PFX。密码不会出现在命令行。
  - [scripts/verify-release-signature.ps1](../scripts/verify-release-signature.ps1)：不修改系统信任库；用 Rust `verify-file` 做固定证书的 Authenticode 完整校验，再核对签名者证书 SHA-256、时间戳证书存在。`-UseSignTool` 可额外执行 `signtool verify /pa`，`-RequireSystemTrust` 可把它变成硬门禁。
  - [scripts/sign-update-manifest.ps1](../scripts/sign-update-manifest.ps1)：用同一 PFX 的 RSA 私钥对清单载荷签 `RSA PKCS#1 v1.5 + SHA-256`，域前缀 `chiron-update-manifest-v1:`，输出 JSON 信封 `{format,payload,signature}`。
- Rust 固定信任锚位于 [trust.rs](../rust/crates/chiron-update/src/trust.rs)：启动时重算嵌入证书 SHA-256 并只接受 `.sha256` 文件中的固定值；证书解析后取出公钥。**无环境变量/配置覆盖入口**。

### 1.4 更新基础（`chiron-update` crate）

新增 [rust/crates/chiron-update/](../rust/crates/chiron-update/)（workspace 成员）：

- [manifest.rs](../rust/crates/chiron-update/src/manifest.rs)：严格 schema（`schema=1`、`app=chiron-desktop`、channel stable/beta、semver、`tag == V{version}`、大小写不敏感重复文件检测、Windows 保留名/路径穿越拒绝、资产名白名单、SHA-256 格式、delta 元数据 base<target 等）；清单信封验签（先验签后解析 payload）；`max envelope 1MiB / payload 512KiB`。
- [client.rs](../rust/crates/chiron-update/src/client.rs)：`UpdateClient::production(version)` 固定 `https://github.com/Athenavi/chiron/releases/latest/download/chiron-update.json` 与下载基址、固定解析主机、重定向白名单、TLS 使用 rustls-native-roots；`check()` 返回 `UpToDate` 或 `Available(UpdateInfo)`（要求候选版本 > 当前版本，stable-only，`min_updater_version` 检查）；`download_asset()` 流式写 `.part`、校验 size+SHA-256、原子 rename，失败清理 `.part`。无自动下载/安装动作。
- [generate.rs](../rust/crates/chiron-update/src/generate.rs)：从 staging 目录收集真实文件 hash/size、计算资产 hash，生成未签名清单载荷；拒绝 symlink、空文件、非法路径。
- [bin/chiron-update-tool.rs](../rust/crates/chiron-update/src/bin/chiron-update-tool.rs)：`emit-manifest`、`verify`（用固定证书验证信封）、`verify-file`（固定证书 Authenticode 验证）、`version`。
- [authenticode.rs](../rust/crates/chiron-update/src/authenticode.rs)：验证 PE Authenticode digest、CMS 签名、签名属性 messageDigest，并用固定证书公钥验证 RSA 签名；不依赖系统证书库。它**不**验证 RFC3161 时间戳链/证书到期时间；时间戳存在性与签名时间由 Windows 检查（`TimeStamperCertificate`）及 CI 签名步骤保证，见“未完成/风险”。
- [apply.rs](../rust/crates/chiron-update/src/apply.rs) + [bin/chiron-updater.rs](../rust/crates/chiron-update/src/bin/chiron-updater.rs)：真实离线文件应用器：校验 plan SHA-256、schema、安装根、每个 staged 文件 hash → 预先备份被替换/删除文件 → 同目录临时文件写入并校验 → Windows `MoveFileExW(REPLACE_EXISTING|WRITE_THROUGH)` 替换 → 删除 → 成功后可选重启；失败按逆序恢复备份并写 `result.json`；有不完整更新锁。支持 `wait_pid`（Windows）与 `launch_exe`，但**尚未接入桌面主程序**。
- [Cargo.toml](../rust/crates/chiron-update/Cargo.toml) 依赖：`reqwest 0.12 (rustls-tls-native-roots, stream)`、`rsa 0.9`、`x509-parser 0.18`、`semver`、`sha2 0.10`、`pe-sign 0.1.10`（固定证书 Authenticode/CMS 解析与验证）、`tokio`、`serde`/`serde_json`、`base64`、`thiserror`、`tracing`、Windows `windows-sys`；build-dep `embed-resource 3.0.12`。
- 说明：`Cargo.lock` 已由 cargo 更新，包含 `chiron-update` 与并行的 `chiron-server`；未手改 lock。

### 1.5 安装器与 CI 工作流

- 新增 [deploy/windows/chiron-installer.nsi](../deploy/windows/chiron-installer.nsi)：
  - Unicode NSIS，`RequestExecutionLevel user`、`SetShellVarContext current`；安装目录 `%LOCALAPPDATA%\Programs\Chiron Desktop`（不碰旧 Electron 目录）。
  - 安装 `chiron-desktop.exe`、`chiron-updater.exe`、`LICENSE`、`THIRD_PARTY_NOTICES.md`、公开证书；写开始菜单/桌面快捷方式、HKCU uninstall 项（DisplayVersion=`${VERSION}`、UninstallString、QuietUninstallString）。
  - 安装/卸载前用 `tasklist` 检测 `chiron-desktop.exe`，运行中则中止；卸载默认**不**删除 `%APPDATA%` 用户数据，也不触碰旧 Electron 数据。
  - `VIProductVersion "${FILE_VERSION}"`，字符串版本 `/FileVersion` 为 `2.270101.1`。
- 新增 [scripts/build-windows-installer.ps1](../scripts/build-windows-installer.ps1)：验证 stage 文件、把 `2.270101.1` 映射成 `2.27.101.1`、调用 `makensis` 输出 setup。
- 新增 [scripts/stage-windows-release.ps1](../scripts/stage-windows-release.ps1)：收集 release 二进制/通知/证书到 stage，并执行 `chiron-desktop --version` 核对版本。
- 新增 [.github/workflows/desktop-rust-release.yml](../.github/workflows/desktop-rust-release.yml)：
  - `push.tags: V2*` 与 `workflow_dispatch`（输入 `sign_and_package`，默认 false）。
  - `build` job（无 secret）：校验 `cargo metadata` 版本和 tag 一致性、`cargo test -p chiron-update --locked`、release 构建、stage、上传带 `chiron-update-tool` 的未签名 artifact。
  - `sign-release` job（仅 tag 或 `sign_and_package=true`，`environment: release`）：下载 artifact → 签两个 exe → 固定证书验签 → 构建/签/验 NSIS → `Compress-Archive` full payload → `emit-manifest` → 签清单 → `verify` → 生成 `SHA256SUMS.txt` → 上传 signed artifact；tag 情况下 `gh release create <tag> <installer> <payload> --draft`，最后 `gh release upload` 清单和校验文件；已有同 tag Release 则拒绝覆盖。
  - 版本/标签跨 job 传递：`build` job 的 `Validate workspace version and tag` 步骤输出 `version`/`tag`，通过 job `outputs` 提供给 `sign-release`；后者在 job 级 `env` 中设置 `VERSION`/`TAG`，并在首个步骤复核 `TAG == "V" + VERSION`、tag 构建时 `GITHUB_REF_NAME == TAG`，然后才进入许可证校验/签名步骤。许可证 owner 追加的 13 项 notice/license 校验（staged、installer、payload）保持原样。
  - 旧 [desktop.yml](../.github/workflows/desktop.yml) 的 tag 触发已从 `v*/V*` 收窄为 `v0*/V0*/v1*/V1*`，`V2*` 只走新 workflow，避免双发；旧栈其余文件未动。
- 未上传 `latest.yml`/`files.json`/blockmap；没有真实 Release 被创建。

## 2. 本地验证结果（本次实际执行）

从 `rust/`：

- `cargo test -p chiron-update`：**18 passed, 0 failed**（trust pin、路径/资产校验、版本映射、生成器、HTTP 检查/下载本地 stub、拒绝降级/错频道、签名篡改、哈希错误、计划绑定、应用替换/备份/失败回滚、非 PE 拒绝）。
- `cargo test -p chiron-desktop config_paths_are_bootstrap_only`：**1 passed**；`cargo test -p chiron-desktop version_flag_text`：**1 passed**。
- `cargo test -p chiron-ui about_section_has_all_translations`：**1 passed**。
- `cargo fmt --all -- --check`：通过（所有 Rust 源已格式化）。
- `cargo clippy -p chiron-update -p chiron-desktop -p chiron-ui --all-targets -- -D warnings`：通过。
- `cargo test -p chiron-update --locked --no-run`：通过（lock 一致）。
- `cargo build -p chiron-desktop --bin chiron-desktop`（debug）后执行 `target\debug\chiron-desktop.exe --version` → `Chiron 2.270101.1`（exit 0，无窗口）。
- 脚本语法：6 个新 PowerShell 脚本全部通过 PowerShell Parser；两个 workflow YAML 用 PyYAML 解析通过（`desktop-rust-release` jobs = build/sign-release）。
- 本地清单端到端（临时目录 + 生产 PFX 路径/密码文件，无秘密输出）：`chiron-update-tool emit-manifest` → `sign-update-manifest.ps1`（生产 PFX）→ `chiron-update-tool verify` 通过；把签名位翻转后 verify 返回 exit 2（`manifest signature is missing or invalid`）。
- 本地 Authenticode：`signtool` 对一份无原签名的 PE 成功签名并带 RFC3161 时间戳；`chiron-update-tool verify-file` 通过；翻转文件字节后 exit 2（PE digest mismatch）；未签名文件 exit 2；`verify-release-signature.ps1` 通过（提示 Windows 信任库尚未信任自签证书，固定证书密码学验证通过）；对测试 NSIS 安装包重复签名+固定证书验证通过。
- NSIS：用临时 stage（占位 exe）执行 `scripts/build-windows-installer.ps1` 成功，生成 setup；`VersionInfo` FileVersion/ProductVersion = `2.270101.1`，数值映射 `2.27.101.1` 已由构建脚本确认（该测试安装包仅用于编译验证，未安装）。
- `stage-windows-release.ps1` 用 debug 二进制在临时目录验证通过（真实读取 `--version`）。

**未运行**：全 workspace `cargo test/clippy`、release profile `cargo build`、真实 tag/workflow、真实 GitHub Release、真机安装/升级/卸载、CUA/桌面窗口。根 agent 统一收尾时执行全量门禁。

## 3. GitHub Secrets / 配置清单

创建 GitHub Environment `release`（建议加 Required reviewers，仅允许 `main` 上的 tag 或受控手动触发），配置 Environment Secrets：

| 名称 | 值 |
| --- | --- |
| `CHIRON_RELEASE_PFX_BASE64` | 生产 PFX 的 base64（`[Convert]::ToBase64String([IO.File]::ReadAllBytes('<上述 PFX 路径>'))`） |
| `CHIRON_RELEASE_PFX_PASSWORD` | 上述 `.password` 文件内容 |

- `GITHUB_TOKEN` 自动提供，`sign-release` job 只在内部声明 `contents: write`。
- 不需要 Ed25519 Secret；旧 Electron 链的 `WIN_CSC_*`/`CHIRON_UPDATE_SIGNING_KEY` 不被新链读取。
- 用户机首次可选信任导入（非自动更新必需）：将公开 `.cer` 导入 `Cert:\CurrentUser\Root` 和 `Cert:\CurrentUser\TrustedPublisher`；不导入也能完成应用内固定证书验签。若要让 Windows/signtool 自身信任，需按公开 `.cer` 指示导入；本次没有修改任何用户证书存储（尝试自动导入 Root 会触发交互式 UI，在此环境被阻止，因此验证脚本改为不写信任库）。
- 若需要重新生成生产证书（客户端尚未发布前可直接轮换）：运行 `scripts\new-release-cert.ps1 -OutDir <仓库外目录> -PublicCertPath rust\crates\chiron-update\trust\chiron-release-codesign.cer -Force`，并同步更新 `.sha256`；之后重新配置 Secrets。

## 4. 未完成 / 未接入项（如实列出）

1. **桌面 UI/启动流程未接更新**：`chiron-update` 库已可用，但 `chiron-desktop` 尚未调用 `check()`、尚未有更新提示/用户确认下载 UI、没有调用 `download_asset`/updater；Settings 只显示版本，没有更新检查入口。因此当前生产版不会在启动时检查 GitHub。
2. **增量/delta 未实现**：清单 schema 已有 `deltas[]` 验证（允许 `chrdelta-v1`），但没有 delta 生成器、下载选择、补丁应用器或任何 delta 资产；实际发布只有 full payload。首个 `V2.270101.1` 本身也无 base；`V2.270101.2` 的 delta 是下一阶段。
3. **完整更新应用流程未接**：`apply.rs` 已真实实现并单测，但主程序尚未生成 plan/调用 `chiron-updater.exe`；没有启动时健康标记、失败后自动回滚/重启旧版、`result.json` 消费 UI、数据库快照或 schema-change 回滚门禁。`requires_installer`、恢复旧安装包等未实现。
4. **release workflow 未做“上传后二次下载校验”独立 job**：当前 job 在上传前用本地/固定证书验证并生成 SHA256SUMS；草稿创建后未自动重新下载核对，也未自动公开（公开仍需人工）。`verify-after-build` 真机验收未做。
5. **release profile 本地未构建**：只在 debug 测试/构建二进制上验证；工作流会执行 release 构建但尚未在 GitHub 上运行。新依赖（`rsa`、`x509-parser`、`pe-sign`、`reqwest` 等）需要 `cargo-deny`/许可证/`THIRD_PARTY_NOTICES.md` 同步审查（本次未改第三方通知）。
6. **时间戳链验证**：固定证书 Authenticode 验证覆盖 PE digest、CMS 签名与 messageDigest，但不独立验证 RFC3161 TSA 链/证书到期；`sign-release-windows.ps1` 使用 `/tr` 时间戳且失败会报错，`verify-release-signature.ps1` 检查 `TimeStamperCertificate` 存在；`signtool verify /pa` 可选。如 CI 需要完整 TSA 链验证，后续加 `-UseSignTool/-RequireSystemTrust` 或扩展验证器。
7. **尚未做真实安装**：NSIS stage 用的是占位二进制做编译和签名验证；真实 release 二进制安装/卸载/升级、旧 Electron 迁移、文件占用、断电恢复、非管理员/杀软等真机验收待做。
8. 旧 Electron 数据/客户端：未迁移、未自动升级、旧 workflow 仍可按旧 tag 手动/旧流程构建；`desktop.yml` 只收窄 tag 触发，旧脚本/旧栈文件未删除。

## 5. 主要风险与待用户动作

- 私钥当前位于本机 `%USERPROFILE%\.chiron\codesign\chiron-release\`，需用户转移到安全位置/密码管理器，并把 PFX base64 与密码配置到 GitHub `release` Environment；不要把 `.pfx`/`.password` 提交或贴到对话/issue。
- 自签名证书不会消除 SmartScreen 首装警告；应用内更新使用固定证书验签，不需要系统信任库；若要 Windows UAC/发布者识别改善，用户需自行将公开 `.cer` 导入当前用户 Root/TrustedPublisher（不是本次测试自动完成的）。
- 正式打 `V2.270101.1` tag 前须确保旧 `desktop.yml` 的新触发范围已合并，且 `release` Environment Secrets 已配置；缺失 Secret 时 tag 的 `sign-release` 会失败（不会产出未签名 Release，这是预期门禁）。
- 文件应用器在 Windows 上使用 `MoveFileExW` 逐文件原子替换与同卷备份；不保证跨文件系统/跨卷场景，安装根和 `%LOCALAPPDATA%\Chiron\updates` 均在用户本机 LocalAppData；`apply_plan` 的 `install_root` 参数与 plan 中根路径经 canonicalize 校验。
- 新依赖许可证与公告需根/维护者在全量门禁时补齐；`pe-sign` 的 license-file 元数据为 MIT（README/仓库声明），需以实际 LICENSE 文件为准复核。
- 本报告所述实现均为未提交工作树改动；由 root 统一全量验证并提交。
