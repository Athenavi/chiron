# Chiron V2.270101.2 发布计划（可执行版）

- 审计时间：2026-12-31 18:25–18:45（Asia/Shanghai）。
- 审计对象：`D:\desket\compare\chiron`，分支 `gpui-kit`，`HEAD=6694c8e`（比 `V2.270101.1` tag `f5a156f` 多 11 个提交）；审计时工作树有 11 个未提交修改（见 §6），之后并行会话仍可能继续改动。
- 本次范围：只读审计与检查；本文件和 `reports/release-notes-2.270101.2.md` 是唯一写入。**本次没有运行 cargo/rustc/build/test，没有 commit/tag/push。**
- 结论：**当前不能发布。** 版本号仍是 `2.270101.1`，`V2.270101.2` tag/Release 不存在；大量新功能未验收，最终全量门禁尚无证据；`cua-driver` 打包改造尚未经过一次发布构建。

## 0. 发布路径摘要

1. 冻结工作树：提交并验收所有功能与未提交修复，确认 `git status` 干净、记录最终 commit。
2. 在允许构建的环境跑完整门禁（§4.1），结果写入新的验证报告。
3. 只 bump 版本与锁文件（§2），提交版本提交；不要改 `min_updater_version`。
4. 在最终提交上打 `V2.270101.2` tag 并推送；或本地按 §1.5 手工出包。
5. 对生成的安装器/payload/清单做签名、哈希、CUA 内容与 `--version` 校验，创建 **draft** Release（§1.6）。
6. 从 Release 下载复核 + 真机安装/升级/回滚/卸载验收（§5），通过后替换发布说明并公开。

## 1. 上一版 V2.270101.1 实际怎么发布

### 1.1 已确认事实

- 公开发布：<https://github.com/Athenavi/chiron/releases/tag/V2.270101.1>（public、latest，published 2026-12-30T19:40:31Z）。
- tag：`V2.270101.1`（annotated）→ commit `f5a156f27d15ae0b365c18c303aaf76f4648429c239c2f82b7c456de0e688c2e`。
- 资产：`chiron-desktop-2.270101.1-win-x64-setup.exe`（11,634,408 B）、`chiron-desktop-2.270101.1-win-x64-payload.zip`（16,544,306 B）、`chiron-update.json`（5,066 B）、`SHA256SUMS.txt`（310 B）。
- 方式：GitHub Actions 的 `Desktop Rust release` run `52816792074` 在排队约 47 分钟后被取消；实际资产由本地执行同一组脚本构建、自签并上传。证据：`reports/release-v2.270101.1-verification.md`、`gh run view 52816792074`。
- 该 tag 同时触发的 `CI` run `52816791909`、`rust` run `52816791815` 结论也是 failure（不是绿）；最新一次 `rust` run `52829084168` 失败在 `actions/checkout@v4` 步骤。**不要宣称 hosted CI 已绿。**
- 更新源固定为 GitHub stable：`https://github.com/Athenavi/chiron/releases/latest/download/chiron-update.json`（`chiron-update/src/client.rs`，运行时不接受任意 URL）。

### 1.2 凭据、证书与环境变量（只列名称，不输出值）

- `release` Environment Secrets 已存在：`CHIRON_RELEASE_PFX_BASE64`、`CHIRON_RELEASE_PFX_PASSWORD`（`gh secret list --env release` 确认，更新时间 2026-12-30T18:48:22Z）。
- 工作流还使用自动 `GH_TOKEN: ${{ github.token }}`；sign job 需要 `contents: write`，并受 `environment: release` 审批约束。
- `scripts/sign-release-windows.ps1`、`scripts/sign-update-manifest.ps1` 接受同样两个环境变量，或本地参数 `-PfxPath`、`-PfxBase64`、`-PasswordFile`；签名脚本会把 PFX 临时导入 `Cert:\CurrentUser\My`，结束后删除证书与临时 PFX，不写仓库。
- 固定项目证书：`rust/crates/chiron-update/trust/chiron-release-codesign.cer`，SHA-256 `835fdb22c2417bde41785937ebb87f8e00505820a03a4cd753f3e86ac9e9efb9`（`trust/chiron-release-codesign.sha256`）。**私钥不在仓库，PFX 由发布 owner 在仓库外保管。**
- 本地依赖：`signtool.exe`（Windows SDK）、`makensis.exe`、`7z.exe`（workflow 检查安装包用）、`gh` 已登录且有 repo 写权限。

### 1.3 实际命令（权威定义：`.github/workflows/desktop-rust-release.yml`）

- 版本/标签校验：`cargo metadata --no-deps --format-version 1 --manifest-path rust/Cargo.toml`，要求 `chiron-desktop` 版本匹配 `^\d+\.\d{6}\.\d+$`，tag 必须等于 `V{version}`（L59-73）。
- 测试/构建：`cargo test -p chiron-update --locked`；`cargo build --release --locked -p chiron-desktop --bin chiron-desktop`；`cargo build --release --locked -p chiron-update --bins`（L76-84）。注意：**发布工作流只跑 chiron-update 测试，不是全量门禁。**
- Stage：`./scripts/stage-windows-release.ps1 -CargoTargetDir 'rust/target' -StageDir 'dist/windows/stage' -Version $env:VERSION`（L88）。脚本清空并重建 stage，复制两个 exe、`LICENSE`、`THIRD_PARTY_NOTICES.md`、`licenses/`、`chiron-release-codesign.cer`、`resources/cua-driver/` 子树，并做文件/哈希/版本检查。
- 工具：复制 `rust/target/release/chiron-update-tool.exe` 到 `dist/windows/tools/chiron-update-tool.exe`（L95）。
- 可执行文件签名：`./scripts/sign-release-windows.ps1 -Path @('dist/windows/stage/chiron-desktop.exe','dist/windows/stage/chiron-updater.exe')`；再做 `./scripts/verify-release-signature.ps1 -VerifierPath dist/windows/tools/chiron-update-tool.exe -Path ...`（L224-235）。底层为 `signtool sign /fd sha256 /tr http://timestamp.digicert.com /td sha256 /sha1 <证书指纹> <文件>`；验签主路径是 `chiron-update-tool verify-file` 对固定证书链/内容做校验，不依赖系统信任库。
- NSIS：`./scripts/build-windows-installer.ps1 -StageDir 'dist/windows/stage' -Version $env:VERSION -OutFile "dist/windows/chiron-desktop-$env:VERSION-win-x64-setup.exe"`，随后对安装器执行同样签名+验签（L237-244）。脚本把 `2.270101.2` 映射为 Windows 四段数值版本 `2.27.101.2`，传入 `/DVERSION=... /DFILE_VERSION=... /DSTAGE_DIR=... /DOUT_FILE=... deploy/windows/chiron-installer.nsi`。
- payload：`Compress-Archive -Path 'dist/windows/stage/*' -DestinationPath "dist/windows/chiron-desktop-$env:VERSION-win-x64-payload.zip" -CompressionLevel Optimal -Force`（L250-251）。
- delta（首个真实增量）：从上一个 stable V2 Release 下载 `chiron-desktop-2.270101.1-win-x64-payload.zip` 并解压为 base tree，调用 `chiron-update-tool generate-delta --asset <name> --base-version 2.270101.1 --base-dir <tree> --target-version 2.270101.2 --target-dir dist/windows/stage --out <bin> --metadata-out dist/windows/delta-metadata-from-2.270101.1.json`（L256-285）。tag 推送时 workflow 自动选最新 stable V2 base；`workflow_dispatch` 默认不选，需传 `delta_base_tag`。
- 清单：`chiron-update-tool emit-manifest --stage-dir ... --version ... --full-asset <payload 文件名> --full-path <payload 路径> --installer-asset <setup 文件名> --installer-path <setup 路径> --delta-metadata <json> --min-updater-version '2.270101.1' --notes '...' --out dist/windows/chiron-update.payload.json`；`./scripts/sign-update-manifest.ps1 -PayloadPath ... -OutputPath dist/windows/chiron-update.json`；`chiron-update-tool verify --envelope dist/windows/chiron-update.json`（L288-302）。
- 校验和：对 installer、payload、`chiron-update.json`、delta `.bin` 逐个 `Get-FileHash -Algorithm SHA256`，写 `dist/windows/SHA256SUMS.txt`（小写哈希 + 两空格 + 文件名，UTF-8 无 BOM，LF）（L303-312）。
- 内容检查：`7z.exe l <setup>` 与 `ZipFile` 条目检查必须包含 25 个已列出的许可证/CUA 文件（`LICENSE`、`THIRD_PARTY_NOTICES.md`、13 个 `licenses/*`、10 个 `resources/cua-driver/**`）以及 `THIRD_PARTY_NOTICES.md` 中的许可证引用（L314-375）；加上两个 exe 与 `.cer` 后，stage 共 28 个文件。

### 1.4 工件路径与命名

| 工件 | 路径/命名 |
| --- | --- |
| 安装器 | `dist/windows/chiron-desktop-<ver>-win-x64-setup.exe` |
| 完整 payload | `dist/windows/chiron-desktop-<ver>-win-x64-payload.zip` |
| 增量 | `dist/windows/chiron-desktop-<ver>-win-x64-delta-from-<base>.bin` |
| 更新清单 | `dist/windows/chiron-update.json`（固定名，Release 中的地址不随版本变） |
| 校验和 | `dist/windows/SHA256SUMS.txt` |
| 中间产物 | `dist/windows/stage/`、`dist/windows/tools/`、`dist/windows/chiron-update.payload.json`、`dist/windows/delta-metadata-from-<base>.json` |
| Release 标题 | `Chiron V<ver>`；tag `V<ver>`，无 `v` 前缀 |

### 1.5 更新清单结构与签名校验

- 明文清单（`Manifest`，`chiron-update/src/manifest.rs`）字段：`schema=1`、`kind="chiron.update.manifest"`、`app="chiron-desktop"`、`channel="stable"`、`version`、`tag`、`published_at?`、`min_updater_version?`、`files[]`（每个文件 `path/size/sha256`，不得为空、不得重复、相对路径）、`full{asset,size,sha256}`、`deltas[]`（`base_version/base_tree_sha256/algorithm="chrdelta-v1"/asset/size/sha256`，默认空）、`installer?{asset,size,sha256}`、`requires_installer`、`notes?`。
- 签名信封（`chiron-update.json`）：`{ "format": "chiron-update-envelope/1", "payload": "<base64(明文 JSON)>", "signature": "<base64(RSA PKCS#1 v1.5 / SHA-256)>" }`。签名原文是 ASCII `chiron-update-manifest-v1:` 拼接 payload 的**原始字节**。同项目证书签名，不另设清单密钥。
- 验签：`chiron-update-tool verify --envelope ...` 用编译期固定证书验签并校验清单全部字段；`check` 只从 GitHub stable URL 拉取清单并验签/防降级（`min_updater_version` 大于当前版本时拒绝）。
- **重要**：V2.270101.2 的 `--min-updater-version` 必须保持 `2.270101.1`，否则正在运行 V2.270101.1 的客户端会被拒绝升级。现有 `chiron-update` 测试把当前应用版本当作 updater 版本比较（`reports/release-v2.270101.1-verification.md` 已实测 `2.270101.0` 被拒）。
- 普通 V2.270101.2 清单的 `files` 应为 **28** 个（2 个 exe + `LICENSE` + `THIRD_PARTY_NOTICES.md` + 13 个 `licenses/*` + 1 个 `.cer` + 10 个 `resources/cua-driver/**`），`full`/`installer` 各 1 项，`deltas` 1 项，`min_updater_version="2.270101.1"`。

### 1.6 可复制的本地等价命令（镜像 workflow）

在仓库根目录用 PowerShell 7；先设置 `CHIRON_RELEASE_PFX_BASE64`、`CHIRON_RELEASE_PFX_PASSWORD`（不要回显），并确保 `gh auth status` 通过。若只走 Actions 可不执行本节。

```powershell
$ErrorActionPreference = 'Stop'
$VERSION = '2.270101.2'; $BASE = '2.270101.1'; $TAG = "V$VERSION"

Push-Location rust
cargo test -p chiron-update --locked
cargo build --release --locked -p chiron-desktop --bin chiron-desktop
cargo build --release --locked -p chiron-update --bins
Pop-Location

./scripts/stage-windows-release.ps1 -CargoTargetDir 'rust/target' -StageDir 'dist/windows/stage' -Version $VERSION
New-Item -ItemType Directory -Force -Path 'dist/windows/tools' | Out-Null
Copy-Item -LiteralPath 'rust/target/release/chiron-update-tool.exe' -Destination 'dist/windows/tools/chiron-update-tool.exe' -Force
./scripts/verify-release-cua-driver.ps1 -Root 'dist/windows/stage/resources/cua-driver' -ExactTree
./scripts/sign-release-windows.ps1 -Path @('dist/windows/stage/chiron-desktop.exe','dist/windows/stage/chiron-updater.exe')
$tool = 'dist/windows/tools/chiron-update-tool.exe'
./scripts/verify-release-signature.ps1 -VerifierPath $tool -Path @('dist/windows/stage/chiron-desktop.exe','dist/windows/stage/chiron-updater.exe')

$installer = "dist/windows/chiron-desktop-$VERSION-win-x64-setup.exe"
./scripts/build-windows-installer.ps1 -StageDir 'dist/windows/stage' -Version $VERSION -OutFile $installer
./scripts/sign-release-windows.ps1 -Path $installer
./scripts/verify-release-signature.ps1 -VerifierPath $tool -Path $installer

$payload = "dist/windows/chiron-desktop-$VERSION-win-x64-payload.zip"
Compress-Archive -Path 'dist/windows/stage/*' -DestinationPath $payload -CompressionLevel Optimal -Force

$deltaAsset = "chiron-desktop-$VERSION-win-x64-delta-from-$BASE.bin"
$deltaMeta = "dist/windows/delta-metadata-from-$BASE.json"
New-Item -ItemType Directory -Force -Path "dist/windows/delta-base/$BASE" | Out-Null
gh release download "V$BASE" --pattern "chiron-desktop-$BASE-win-x64-payload.zip" --dir 'dist/windows/delta-base' --clobber
Expand-Archive -LiteralPath "dist/windows/delta-base/chiron-desktop-$BASE-win-x64-payload.zip" -DestinationPath "dist/windows/delta-base/$BASE/tree" -Force
& $tool generate-delta --asset $deltaAsset --base-version $BASE --base-dir "dist/windows/delta-base/$BASE/tree" --target-version $VERSION --target-dir 'dist/windows/stage' --out "dist/windows/$deltaAsset" --metadata-out $deltaMeta

& $tool emit-manifest --stage-dir 'dist/windows/stage' --version $VERSION `
  --full-asset "chiron-desktop-$VERSION-win-x64-payload.zip" --full-path $payload `
  --installer-asset "chiron-desktop-$VERSION-win-x64-setup.exe" --installer-path $installer `
  --delta-metadata $deltaMeta --min-updater-version '2.270101.1' `
  --notes "Chiron $TAG for Windows x64. See the GitHub Release page for details." `
  --out 'dist/windows/chiron-update.payload.json'
./scripts/sign-update-manifest.ps1 -PayloadPath 'dist/windows/chiron-update.payload.json' -OutputPath 'dist/windows/chiron-update.json'
& $tool verify --envelope 'dist/windows/chiron-update.json'

$assets = @($installer, $payload, 'dist/windows/chiron-update.json', "dist/windows/$deltaAsset")
$lines = foreach ($a in $assets) { $h = (Get-FileHash -LiteralPath $a -Algorithm SHA256).Hash.ToLowerInvariant(); "$h  $(Split-Path -Leaf $a)" }
[IO.File]::WriteAllLines((Join-Path (Get-Location) 'dist/windows/SHA256SUMS.txt'), $lines, (New-Object Text.UTF8Encoding($false)))
```

发布前再核对清单明文（期望显示 `2.270101.2`、`V2.270101.2`、`2.270101.1`、28、delta 文件名）：

```powershell
$envl = Get-Content 'dist/windows/chiron-update.json' -Raw | ConvertFrom-Json
$m = [Text.Encoding]::UTF8.GetString([Convert]::FromBase64String($envl.payload)) | ConvertFrom-Json
$m.version; $m.tag; $m.min_updater_version; $m.files.Count; $m.deltas.asset
```

上传（先 draft；`gh release create` 会把安装器和 payload 作为首批资产，清单必须最后上传）：

```powershell
gh release create $TAG $installer $payload --draft --title "Chiron $TAG" --notes-file reports/release-notes-2.270101.2.md
gh release upload $TAG 'dist/windows/chiron-update.json' 'dist/windows/SHA256SUMS.txt' "dist/windows/$deltaAsset"
```

人工复核通过后公开（或先 `gh release edit $TAG --notes-file reports/release-notes-2.270101.2.md` 再公开）：

```powershell
gh release edit $TAG --draft=false --latest
```

> `scripts/publish_release.py` 是旧 Electron 链（检查 `latest.yml`/`.sig`/`files.json`）的脚本，**不要用于本次 V2 发布**。Actions 与本地手工二选一：若 tag 推送已让 Actions 创建 draft，就不要再本地 `gh release create` 同名 tag（workflow 会拒绝覆盖已有 Release）。

## 2. 版本升级清单（必须改 / 不应改）

### 2.1 必须同步升级

| 文件:行 | 当前 | 改为 | 说明 |
| --- | --- | --- | --- |
| `rust/Cargo.toml:19` | `2.270101.1` | `2.270101.2` | 唯一产品版本来源（workspace.package.version） |
| `rust/Cargo.lock:1101,1119,1142,1150,1187,1202,1231,1244,1271,1281,1297,1321` | 12 个 crate 的 `2.270101.1` | `2.270101.2` | 不要手改，按 §2.2 用 Cargo 重新生成 |
| `deploy/windows/chiron-installer.nsi:6,9` | `2.270101.1` / `2.27.101.1` | `2.270101.2` / `2.27.101.2` | 脚本内默认值；构建脚本用 `/D` 覆盖，仍应同步 |
| `rust/crates/chiron-desktop/src/main.rs:743` | `assert_eq!(env!("CARGO_PKG_VERSION"), "2.270101.1")` | `"2.270101.2"` | 编译期版本断言，不改则测试失败 |
| `rust/crates/chiron-ui/src/pages/settings.rs:6281` | `assert_eq!(crate::VERSION, "2.270101.1")` | `"2.270101.2"` | 同上 |

`chiron-desktop/build.rs` 与 `chiron-update/build.rs` 从 `CARGO_PKG_VERSION` 自动生成 PE 文件版本；`chiron-update/src/version.rs` 的映射把 `2.270101.2` 映射为 `2.27.101.2`，无需改代码。`rust/crates/*/Cargo.toml` 全部使用 `version.workspace = true`，不逐个改。`--version`、UI `VERSION`、服务端 `/v1/meta` 的 `server_version`、更新器版本都由 `env!("CARGO_PKG_VERSION")` 派生。

### 2.2 Cargo.lock 更新方式

```powershell
# 先改 rust/Cargo.toml:19 为 2.270101.2
cd rust
cargo update --workspace        # 只刷新 workspace 成员版本
cargo metadata --locked --no-deps --format-version 1 > $null   # 校验 lock 与 manifest 一致
cd ..
git diff -- rust/Cargo.lock     # 期望仅 12 个 workspace 包版本变化，无依赖增删/换版本
```

若 `cargo update --workspace` 未刷新版本，执行一次不带 `--locked` 的 `cargo check --workspace`（或 `cargo metadata --no-deps`）让 Cargo 重写工作区包的 lock 条目，再用 `cargo build --release --locked` 验证。任何额外 diff 都要回退排查。

### 2.3 其余引用：保留，不要全局替换

| 文件:行 | 内容/用途 | 处理 |
| --- | --- | --- |
| `.github/workflows/desktop-rust-release.yml:21` | `delta_base_tag` 示例 `V2.270101.1` | 保留 |
| `.github/workflows/desktop-rust-release.yml:296` | `--min-updater-version '2.270101.1'` | **本版必须保持 2.270101.1**；以后参数化时再改 |
| `scripts/build-windows-installer.ps1:76` | 报错示例 `(for example 2.270101.1)` | 保留 |
| `rust/crates/chiron-desktop/build.rs:51` | 映射注释示例 | 保留 |
| `rust/crates/chiron-update/src/version.rs:9,82,84-85,99,101` | 映射函数示例/测试（`2.270101.1→2.27.101.1`、非法输入） | 保留（语义样例，不是产品版本） |
| `rust/crates/chiron-update/src/{manifest.rs:347,372,447,450; generate.rs:163,166,170,174,180-181; delta.rs:1230,1284,1288,1302,1344,1423,1431,1433,1450,1467,1513; client.rs:442,543,581,594,636,648,670-671}` | 旧版本作为 base/fixture，或 `2.270101.1→2.270101.2` 的 delta 夹具 | 保留 |
| `rust/crates/chiron-update/tests/{common/mod.rs:210,220-221; offline_tool.rs:68,123; service_update.rs:55,58,75,103,166,210,251,273,336,391}` | 更新器测试 base/旧版本夹具 | 保留 |
| `rust/crates/chiron-desktop/src/{update_host.rs:814,852,878,1042,1105,1108; device/protocol.rs:521}` | 测试中的当前版本/协议 client_version 夹具 | 保留 |
| `rust/crates/chiron-server/src/device_contract.rs:967,976`、`rust/crates/chiron-server/tests/device_bridge.rs:274` | 协议 `client_version` 夹具 | 保留 |
| `rust/crates/chiron-client/src/server_meta.rs:208,218` | `/v1/meta` 响应 JSON/断言夹具 | 保留 |
| `rust/crates/chiron-ui/src/pages/{login.rs:3013,3028; schema_mismatch.rs:352,372; welcome.rs:333; startup_center.rs:405; settings.rs:6484,6497,6546,6549,6647,6654,6660,6682,6722,6743,6772,6782,6819,6916,6917,6957; shell.rs:2432}` | 测试用 `server_version`/`StubUpdateSource` 版本 | 保留（不是产品版本；`settings.rs:6281` 才是编译期断言） |
| `docs/prd-gpui-kit-rewrite.md`、`docs/overhand.md`、`docs/dsh-visual-redesign.md`、`reports/*.md` | 历史发布/阶段状态记录 | V2.270101.1 的历史记录不改；发布完成后再另行更新“当前版本”状态描述，不批量替换 |
| `frontend-vue/package.json`（`1.261229.5`） | 旧 Electron 栈版本 | 不涉及本次 Rust 发布，不改；没有 Rust 侧 package.json/tauri 配置需要 bump |

## 3. resources/cua-driver 打包核对与 release profile

- **已纳入发布链路（提交 `a99ce16`，HEAD 已包含）**：`scripts/stage-windows-release.ps1` 从 `resources/cua-driver` 复制 manifest、README、LICENSE、`upstream/node-runtime-NOTICE.md` 与 `win32-x64/` 下 6 个文件，共 10 个；调用 `verify-release-cua-driver.ps1 -ExactTree` 逐文件校验字节数/SHA-256 与 `--version`；不复制上游归档与 Sigstore 证据。`deploy/windows/chiron-installer.nsi:75-80` 用 `File /r` 原样打包整个子树；卸载 `RMDir /r "$INSTDIR\resources\cua-driver"`。workflow 在 stage 与最终安装器/payload 上都检查这 10 个文件及许可证引用（L142-219、L314-375）。
- **运行时校验**：`rust/crates/chiron-engine/src/cua/driver.rs` 固定 `manifest.json` 为 4608 B、SHA-256 `7b6385a90ef758c81d878f30e52010ef035a733d80104c561d82b2033f5ec65e`（与审计时仓库文件实测一致），固定 `cua-driver.exe` 33,989,968 B / `343d6e76…185042`，并要求逐文件哈希一致、`--version` 输出 `cua-driver 0.73.7`；不匹配即 fail-closed，不启动驱动。
- **release profile**：`rust/Cargo.toml` 及各 crate 没有 `[profile.release]`/`strip`/`lto`/`panic=abort` 配置，使用 Cargo 默认 release profile；`resources/cua-driver` 在仓库根目录、不属于任何 crate，**不会**被 Cargo 裁剪/打包，只通过 stage 脚本 + NSIS 进入安装器与 payload。`rust/crates/chiron-desktop/build.rs` 只嵌入 `resources/icon.ico`（窗口/托盘图标），不嵌入 CUA。
- **需检查点**：`rust/Cargo.toml`（profile 缺失是否可接受）、`rust/crates/chiron-desktop/Cargo.toml`/`build.rs`、`scripts/stage-windows-release.ps1`、`scripts/verify-release-cua-driver.ps1`、`scripts/build-windows-installer.ps1`、`deploy/windows/chiron-installer.nsi`、`.github/workflows/desktop-rust-release.yml`。构建后必须确认 stage 文件数是 28、`chiron-update.json` 的 `files.Count=28`、安装目录存在 10 个 CUA 文件、`verify-release-cua-driver.ps1 -Root <installed>\resources\cua-driver -ExactTree` 通过。
- **风险**：`.gitignore` 根规则忽略 `*.exe`/`*.dll`，靠 `resources/cua-driver/.gitignore` 的 5 条否定规则放行；新增资产时若不同步该文件，`git add` 会漏掉二进制（当前 `git ls-files resources/cua-driver` 为 16 个文件，5 个 PE 已在索引中）。stage 每次递归删除并重建，构建前不要手工往 stage 放文件。

## 4. V2.270101.2 执行清单

### 4.1 冻结与全量门禁（发布 owner 执行；本次未执行）

- [ ] 把 11 个未提交修改（§6）连同其对应测试提交；确认没有其他并行会话改动、`git status --porcelain -uall` 干净。
- [ ] 以最终提交重新跑全量门禁（workflow `rust.yml` 的定义）：

```powershell
cd rust
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
$env:RUSTDOCFLAGS = '-D warnings'; cargo doc --workspace --no-deps; Remove-Item Env:\RUSTDOCFLAGS
cargo check -p chiron-web -p chiron-client --target wasm32-unknown-unknown
cargo test -p chiron-update --locked
cd ..
python scripts/check_parity.py
powershell.exe -NoProfile -ExecutionPolicy Bypass -File scripts/verify-cua-driver.ps1
```

- [ ] 将最终测试计数、失败/忽略数、clippy/fmt/rustdoc/wasm 结果写入新的 `reports/release-v2.270101.2-verification.md`。**不要沿用旧数字**（`docs/prd-gpui-kit-rewrite.md` 的 1361 passed 是更早快照）。审计时并行日志显示过 `chiron-ui` 媒体库测试 2 个失败与未使用导入告警，之后仍在修改；不能用过程日志替代最终全量结果。
- [ ] 复核 §2 版本 bump、CUA 校验、`check_parity.py`。

### 4.2 版本提交与 tag

- [ ] 在 §2 文件改完后，按 §2.2 更新 `rust/Cargo.lock`；提交（例如 `chore(release): 2.270101.2`）。
- [ ] 保证 tag 指向的提交包含全部改动（未提交文件不会进入构建）；tag 名 `V2.270101.2`，与 `rust/Cargo.toml` 的 `2.270101.2` 一致。
- [ ] 不要把 tag 打在未评审分支上：workflow 只校验 tag==V+版本，**不校验是否已合入 main**；按项目决定在 `main`（或明确批准的 release 提交）上打 tag。当前 `gpui-kit` 仍远未追平 `main`，是否先合并由 lead 决定。
- [ ] `git push origin <branch> refs/tags/V2.270101.2` 会触发 `Desktop Rust release`（也触发 `CI`/`rust`，见 §6）；不要同时再手工创建同名 draft。

### 4.3 Actions 路径（可选，需排队）

- `workflow_dispatch` 只构建 artifact，不创建 Release；`sign_and_package=true` 时用 `release` Environment 签名打包但不建 Release；tag 推送才自动建 draft。演练 delta 时需显式传 `delta_base_tag=V2.270101.1`（dispatch 默认不自动选 base）。
- 预计排队风险高：上一版 tag 的 release run 排队约 47 分钟后被取消，伴生 CI/rust run 也非绿；为每次 run 预留时间并准备 §1.6 本地兜底。
- workflow 生成的 draft body 是自动文案，不读取 `reports/release-notes-2.270101.2.md`；人工复核后用 `gh release edit V2.270101.2 --notes-file ...` 替换，再公开。

### 4.4 发布前必须完成的复核（draft 上）

- [ ] `gh release view V2.270101.2 --json assets,isDraft,isPrerelease,tagName`：恰好 5 个资产（setup、payload、`chiron-update.json`、`SHA256SUMS.txt`、`chiron-desktop-2.270101.2-win-x64-delta-from-2.270101.1.bin`），isDraft=true。
- [ ] 重新从 draft 下载全部资产（`gh release download V2.270101.2 --dir <空目录>`），逐项与 `SHA256SUMS.txt` 比 SHA-256。
- [ ] `chiron-update-tool verify --envelope <dir>\chiron-update.json` 通过；`verify-file --path` 对 setup 与安装后的 exe 通过；`scripts/verify-release-signature.ps1` 通过。
- [ ] 安装器/payload 的 CUA 10 文件与许可证内容校验通过（§3）。
- [ ] 发布说明按最终验收结果更新（把“待验收后发布”改为实际状态，删除未完成声明），并确认没有“已追平 main”等不实表述。
- [ ] 真机验收（§5）通过后 `gh release edit V2.270101.2 --draft=false --latest`。

## 5. 安装、升级、回滚与卸载验证

### 5.1 当前自动化环境可完成（需要可运行的 Windows + 构建产物）

1. **资产哈希/验签/清单**：按 §4.4 下载后比对 `SHA256SUMS.txt`、`verify --envelope`、`verify-file`、`verify-release-signature.ps1`；离线可做。
2. **CUA 资源**：`powershell.exe -NoProfile -ExecutionPolicy Bypass -File scripts/verify-release-cua-driver.ps1 -Root "$target\resources\cua-driver" -ExactTree`（可加 `-CheckSignature`；默认会执行 `cua-driver.exe --version`，不会启动服务）。安装后主 exe 应输出 `cua-driver 0.73.7`。
3. **静默安装到隔离目录**（需要空格更少的测试目录；`/D=` 必须最后且不能带引号；**会写当前用户 HKCU、开始菜单和桌面快捷方式**，只在一次性 Windows VM/测试账户执行）：

```powershell
$setup = Join-Path $dir 'chiron-desktop-2.270101.2-win-x64-setup.exe'
$target = 'C:\ChironTest-2.270101.2'
$p = Start-Process -FilePath $setup -ArgumentList '/S', "/D=$target" -Wait -PassThru
"install exit=$($p.ExitCode)"
& "$target\chiron-desktop.exe" --version          # 期望 Chiron 2.270101.2
(Get-Item "$target\chiron-desktop.exe").VersionInfo.FileVersion   # 期望 2.270101.2（数值固定版本 2.27.101.2）
(Get-Item $setup).VersionInfo.FileVersion        # 期望 2.270101.2（映射 2.27.101.2）
```

4. **安装内容**：`$target\chiron-updater.exe`、`licenses/` 13 个文件、`resources/cua-driver/` 10 个文件、`chiron-release-codesign.cer` 都存在；`--version` 与文件版本如上。
5. **服务健康检查**：安装器不带 `chiron-cli`。开发/CI 可用已构建的 CLI 起独立网关：`chiron-cli.exe serve --data-dir <空目录> --bind 127.0.0.1:18080`，另一窗口 `chiron-cli.exe health --url http://127.0.0.1:18080`（`/healthz` 返回 `{"status":"ok"}` 则退出 0）。安装版本地模式使用 `127.0.0.1:<临时端口>`（端口 0）的内嵌网关，需从日志 `embedded gateway listening on loopback`/运行时界面确认真实端口后 `Invoke-RestMethod http://127.0.0.1:<port>/healthz`。
6. **更新检查/下载/签名验证（离线部分）**：发布前用 `chiron-update-tool verify --envelope` + `plan-update --help` 的离线参数对本地产物做 plan（不安装）；`apply-plan` 可在隔离目录演练。公开发布后在 test VM 上运行 `chiron-update-tool check --current-version 2.270101.1`，应得到可更新到 `2.270101.2`，而 `--current-version 2.270101.0` 应被 `min_updater_version` 拒绝。
7. **卸载与清理**（隔离 VM）：

```powershell
Start-Process -FilePath "$target\uninstall.exe" -ArgumentList '/S' -Wait
for ($i = 0; $i -lt 60 -and (Test-Path -LiteralPath $target); $i++) { Start-Sleep -Seconds 1 }
Test-Path -LiteralPath $target    # 期望 False
```

验证 HKCU `Uninstall\ChironDesktop`、`Software\Chiron\Desktop` 与快捷方式已移除；**卸载不删除 `%APPDATA%\Chiron\v2` 用户数据**（设计如此），测试用临时账户数据单独清理，勿删真实用户数据。

### 5.2 必须真机交互/VM 验收（不能由当前自动化替代）

- 干净 Windows 10/11 x64 非管理员账户：SmartScreen/自签证书提示、开始菜单/桌面快捷方式、安装后首次启动、登录、主窗口渲染与高 DPI/输入法（无 CUA/桌面会话时可做部分自动化）。
- 桌面壳：托盘图标/菜单、原生通知、全局快捷键、Quick Ask 弹窗（同一登录态；Esc 关闭/Enter 提交）、“聚焦 Chat”只能激活主窗口并切页、不保证输入框焦点（`quick_ask.rs` 注释）。
- 远程模式 + 设备桥/CUA：设置 connection=remote → `/v1/meta` 探测 → 登录（DPAPI token）→ 开启 `CHIRON_DEVICE_FS=1` / `CHIRON_CUA=1` 重启 → Admin/Settings 设备列表、ticket/WS 连接、文件读取、CUA 本地 once 同意弹窗、拒绝/超时/无交互桌面 fail-closed、撤销后断开。**默认关闭；非 opt-in 不启动**。
- 应用内更新：Settings 检查 → 用户确认 → 下载 → 校验 → 安装；`chiron-updater` 等待退出/备份/替换/失败回滚/重启；从 V2.270101.1 到 V2.270101.2 的 delta 路径与强制 full 回退；**V2.270101.1→.2 是本项目首次真实 delta，必须实测**；健康启动/回滚成功后才算完成。
- 卸载后数据保留、升级保留 `%APPDATA%\Chiron\v2`，旧 Electron `%LOCALAPPDATA%\Programs\Chiron` 与 `%APPDATA%\Chiron` 旧数据不被迁移/删除（启动后新增 `v2` 除外）。
- 发布后 `gh release view` 资产、`gh api repos/Athenavi/chiron/releases/latest`、客户端实际下载（GitHub 重定向/CDN）以及分钟级排队/限流。

## 6. 风险与仍缺失的发布前置项

1. **未冻结/未验收**：审计时 `git status` 有 11 个未提交修改：`rust/crates/chiron-desktop/src/tray_host.rs`、`chiron-engine/src/workspace.rs`、`chiron-gateway/src/approvals_recovery.rs`、`chiron-gateway/src/media_complete.rs`、`chiron-gateway/tests/media_complete.rs`、`chiron-store/tests/media.rs`、`chiron-store/tests/memory_automation.rs`、`chiron-ui/src/pages/media_library.rs`、`chiron-ui/src/pages/plugins/mcp.rs`、`chiron-ui/src/pages/settings_device.rs`、`chiron-ui/src/pages/settings_security.rs`，以及并行会话可能继续产生的改动。其中 `media_complete.rs` 是用户可见的“移动到根目录”修复，其余多为测试/编译适配；必须全部提交并验收。
2. **没有最终全量门禁证据**：本次未跑测试；旧日志/报告不能覆盖当前 11 个提交 + 未提交修改。发布工作流本身只跑 `cargo test -p chiron-update --locked`，不会替全量测试把关；fmt/clippy/rustdoc/wasm 也不在发布工作流里。
3. **Actions 不可靠**：上一版 release 排队 ~47 分钟后取消；同一 tag 的 CI/rust 均为 failure；最新 rust run 在 checkout 失败。hosted CI 不绿，需预留时间并走 §1.6 本地路径。
4. **签名凭据可用但需人工审批**：`release` Environment 的两个 Secret 名称已确认存在，但 value 不可审计；需要 owner 在发布时确保 PFX/密码仍有效、`release` 审批人可及时批准、证书指纹未变。自签证书仍在 Windows 上触发发布者未知/SmartScreen（预期行为，非发布失败）。
5. **版本升级与 tag 未做**：`rust/Cargo.toml` 仍 2.270101.1，未创建 V2.270101.2 tag/Release；不要用旧 `dist/windows` 产物混入新版本。
6. **首次真实 delta 未验证**：workflow 会自动生成 `delta-from-2.270101.1.bin`，但没有本轮生成/下载/应用/回滚证据；base 自动选择依赖已公开的 stable V2 Release，若选错或下载失败 workflow 会失败。`min_updater_version` 必须保持 2.270101.1（改错会阻断现有用户升级）。
7. **CUA 集成未经真实发布构建**：打包、stage 校验、NSIS 内容检查已写进提交，但没有任何一次构建/安装产物证明 28 文件清单与安装树 10 个 CUA 文件真实存在；本报告只做了静态核对与仓库 manifest 哈希核对。
8. **真机验收缺口**：GUI/托盘/通知/快捷键/Quick Ask、远程设备桥与 CUA 同意、应用内更新（含回滚）、delta、真实安装器/卸载、旧 Electron 共存均未在本轮验收；发布说明中相关条目必须标注待验收。
9. **范围/宣传风险**：`main` parity 台账最近一次快照（`b40b285`，含当时未提交项）仍为 699 项中 19 done / 110 partial / 570 pending（680 open）；之后提交未重算。不得写“已追平 main”，不得把后端已实现但 UI 未接入的能力写成用户可用。
10. **发布说明流程缺口**：workflow 的 draft body 不读 `reports/release-notes-2.270101.2.md`；需要在 publish 前 `gh release edit --notes-file`，否则公开的仍是自动文案。`scripts/publish_release.py` 不适用于 V2 链。

**最小放行顺序**：冻结并提交 → 最终提交全量门禁通过 → bump 版本/lock → 本地或 Actions 构建签名 → 自动哈希/验签/清单/CUA 校验 → draft → 下载复核 + 真机安装/首次 delta 升级/回滚/卸载 → 更新说明 → 公开。
