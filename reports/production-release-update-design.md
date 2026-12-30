# Chiron Windows 单机桌面生产版：版本管理、自签名安装包、GitHub Release 更新与增量更新设计

- 日期：2026-12-30（Asia/Shanghai）
- 仓库 / 分支 / 基线：`D:\desket\compare\chiron` / `gpui-kit` / `HEAD = 1068f37`
- 性质：**只读调研与设计**。未修改任何代码、既有文档、CI、Cargo 或运行配置，未 commit/checkout/stash/push，未运行全量 Cargo、浏览器或 CUA；本文件是唯一新增物。工作树中的其他未提交改动（见 `git status`）不属于本次结论。
- 已确认的生产决策（用户）：首版只做 Windows 单机桌面；验证完成后直接切 `main`；自签名代码签名证书由项目生成并固定信任（公钥/证书/指纹入库或随更新器固定，私钥由用户放入 GitHub Secret 或本机安全位置）；GitHub Releases 是唯一更新地址（`https://github.com/Athenavi/chiron`）；**启动时检查、用户确认后下载安装**；必须实现增量/差异更新；无需保留/迁移旧库；新版本号 `V2.270101.1`（Cargo `2.270101.1`）。
- 追加约束（lead，2026-12-30）：最小化环境变量与硬编码可调项。生产可调项统一进入动态配置模型（本机 `config.json`，后续可由后端/管理配置下发），只有 bootstrap 和密钥引用保留环境变量；**不新增 `CHIRON_UPDATE_*` 之类的环境变量**；信任锚与安全不变量必须编译期固定。
- 当前边界：本报告不把任何尚不存在的安装器、更新器、签名或发布链写成已完成。PRD §7.7 的桌面集成和 §13.1 的安装/签名/更新 job 仍是未接线项，`reports/legacy-retirement-readiness.md` 也确认 Rust 没有安装器/更新器。下文的 Rust 模块、脚本与 workflow 名均为**建议新增项**。

## 0. 结论摘要

**推荐形态（一句话）**：NSIS 每用户安装器负责首次安装/卸载；应用内的 `chiron-update` 库负责启动检查、清单验签、下载与 staging；独立的 `chiron-updater.exe` 负责应用退出后的可回滚文件替换与重启；更新走 GitHub Releases 上的全量 payload 或按 base 版本生成的二进制 delta；所有元数据由与 Authenticode **同一张自签 RSA 证书**签名并用编译期 SHA-256 指纹固定；运行时可调项只来自 `config.json`。

| 维度 | 推荐 | 关键取舍 |
| --- | --- | --- |
| 版本 | 唯一真相是 [rust/Cargo.toml](../rust/Cargo.toml) 的 workspace 版本 `2.270101.1`；tag 必须等于 `V{version}` | Release job 不改写任何源文件；不再沿用旧 `desktop.yml` 用 tag 改 `package.json` 的做法 |
| 安装器 | 纯 NSIS 3.x、每用户、无需管理员、固定默认目录 | 放弃 MSI（版本字段限制更严）、第一阶段不自己做安装器 |
| 安装目录 | 新目录 `%LOCALAPPDATA%\Programs\Chiron Desktop`，与旧 Electron 的目录分开 | 避免新旧 NSIS 互相删除对方文件；旧版由迁移流程卸载 |
| 用户数据 | 建议使用新的数据根（如 `%APPDATA%\Chiron\v2`），不读旧库 | **当前 `config.rs` 仍默认 `%APPDATA%\Chiron`，与旧 Electron 共用 `config.json`，实现时必须处理**（见 §2.4） |
| 代码签名 | 一张项目自签 RSA-3072 代码签名证书；`signtool` SHA-256 + RFC3161 时间戳；指纹/证书编译期固定 | 自签名不等于 SmartScreen 信任；用户首次安装仍会见到警告 |
| 清单签名 | 用**同一张证书的私钥**对清单载荷做 SHA-256 + RSA PKCS#1 v1.5 分离签名，清单装在小信封里；运行时用固定证书公钥验签 | 不引入第二把 Ed25519 更新密钥；同一信任锚覆盖 Authenticode 与清单；方案是自定义格式但很小、可测试 |
| 运行时验签 | 自动更新路径的信任来自固定证书 + 清单签名 + 清单内 SHA-256；Authenticode 在 CI 强制验证并可用于用户手动安装；**不依赖用户先把证书装进系统根** | 若改用 WinVerifyTrust 做运行时门禁，则用户必须先导入证书，否则更新会被拒绝（备选，见 §3.6） |
| 更新执行 | 应用只下载、验签、应用 delta 到 staging；`chiron-updater.exe` 离线校验已 staging 的文件，备份后逐文件替换，失败回滚，成功重启并做健康确认 | 不直接用 NSIS 或 `self_update` 替换正在运行的 exe；全量/增量共用同一应用器 |
| 增量 | 仅对变化文件生成 per-base 二进制补丁（建议 CDC + zstd 的自有 `chrdelta-v1`，或评估成熟 bsdiff 实现），保留最近 K 个稳定 base；永远保留全量回退 | 不 patch NSIS 安装包；不依赖 GitHub Range 下载；首版 V2.270101.1 无 base，V2.270101.2 才首次有 delta |
| 配置 | 编译期 `BuildTrust` + 安装期只读上下文 + `config.json` 的 `updates` 偏好；无新增环境变量 | 证书、仓库、URL/主机白名单、算法、安装根、用户确认边界不可配置；检查开关、频道、限速/清理参数可配置且有上限 |
| 旧链切换 | 新 workflow 只接 `V2*`（或 `V[2-9]*`）；旧 `desktop.yml` 的 tag 触发必须先收窄到旧 `V0*/V1*` 或移除，再打 `V2.270101.1` | 否则两个 workflow 会对同一 tag 各建一次 Release；旧 `latest.yml`/`files.json` 资产不应混入新 Release（除非明确做一次性迁移，见 §7.2） |

**前置事实（核对结果）**

- [rust/Cargo.toml](../rust/Cargo.toml) 当前 workspace 版本为 `0.1.0`；10 个成员 crate 全部用 `version.workspace = true`（如 [chiron-desktop/Cargo.toml](../rust/crates/chiron-desktop/Cargo.toml)），没有独立的版本来源。
- [chiron-desktop/src/main.rs](../rust/crates/chiron-desktop/src/main.rs) 目前是单二进制 `chiron-desktop.exe`：加载配置 → 校验契约 → 单实例 → 同进程启动仅回环的内嵌网关 → GPUI 窗口；没有更新检查、版本 UI 或 Windows 版本资源。`rust/` 下没有找到 `build.rs`、`.rc`、`.ico`、`.manifest`。
- [rust.yml](../.github/workflows/rust.yml) 仅做 fmt/clippy/test/rustdoc/wasm CI，无 release 产物；[desktop.yml](../.github/workflows/desktop.yml) 仍构建 Electron + Go + Python 旧栈，tag 触发 `v*`/`V*`，出包后上传 `*-win-x64.exe` 和 `latest.yml` 到**草稿** Release，再由 [publish_release.py](../scripts/publish_release.py) 人工公开。
- 旧 Electron 栈**已有**一套成熟的参考实现：[new-codesign-cert.ps1](../scripts/new-codesign-cert.ps1)（自签代码签名证书）、[sign-windows.ps1](../scripts/sign-windows.ps1)（多模式验签）、[update-pubkey.cjs](../frontend-vue/electron/update-pubkey.cjs) 与 [sign-update.mjs](../scripts/sign-update.mjs)（Ed25519 清单/安装包签名）、[update-incremental.cjs](../frontend-vue/electron/update-incremental.cjs) 与 [build-file-manifest.mjs](../scripts/build-file-manifest.mjs)（逐文件清单、zip Range、补丁）、[cmd/chiron-updater/main.go](../cmd/chiron-updater/main.go)（staging 校验、备份、替换、回滚、重启）。它证明这些流程在 Windows 上可做，但其二进制属于待退役旧栈，不能直接给 Rust 版复用。
- **旧链的增量目前并未真正接通**：`desktop.yml` 没有调用 `sign-update.mjs` 或 `build-file-manifest.mjs`，上传列表里也没有 `files.json` / `files.json.sig`；只有 `ci.yml` 构建 Go 更新器。不要因为仓库里有旧增量代码就认为线上已有增量资产。
- 配置现状：[config.rs](../rust/crates/chiron-desktop/src/config.rs) 从 `CHIRON_CONFIG_PATH`（或 `CHIRON_DATA_DIR`）定位 `config.json`，默认目录 `%APPDATA%\Chiron`；已有 `CHIRON_API_BASE_URL`、`CHIRON_REQUEST_TIMEOUT_SECS` 两个覆盖项，`Config::save_to` 是临时文件 + 改名的原子写实现，但目前未被桌面 UI 使用。SQLite 文件名是 `chiron.db`（[runtime.rs](../rust/crates/chiron-desktop/src/runtime.rs) 的 `STORE_FILE_NAME`），schema 版本独立在 [migrations.rs](../rust/crates/chiron-store/src/migrations.rs)（当前 `SCHEMA_VERSION = 14`）。`config.json` 目前没有 `updates` 段。

---

## 1. 版本策略与版本来源

### 1.1 版本号规则

- 生产版本号语义：`V<major>.<YYMMDD>.<seq>`，本次为 **`V2.270101.1`**。Cargo semver 必须是 `2.270101.1`（三个数字段）；tag 一定是 `V2.270101.1`，不得写成 `v2...` 或四段。`V` 前缀只属于 git tag 和面向用户的展示，不进入 Cargo 版本或清单 `version` 字段。
- **唯一真相**是 `rust/Cargo.toml` 的 `[workspace.package].version`。发布 job 只读取并校验它，不在 CI 中改写任何跟踪文件。发版前把版本、必要的 `Cargo.lock` 更新、发布说明一起合并到 `main`，再在 `main` 上打 tag；不在 `gpui-kit` 或功能分支直接打正式 tag。当前 PRD §15 的 D-3“v2.0 / 未拍板”是旧表述，以实现时同步更新文档为准，本次不改 PRD。
- 独立版本面**不得**跟随应用版本：SQLite `SCHEMA_VERSION`（当前 14）、SSE `version=2`、`contracts/*.json` 的契约版本、更新清单 `schema`、`plan` schema、delta 格式版本、诊断信息里的构建提交（可选 `CHIRON_BUILD_SHA` 只在 CI 注入为编译期常量，用于日志/支持，不参与升级比较）。

### 1.2 所有需要同步的版本来源

| 版本面 | 来源 / 生成方式 | 现状 | 目标要求 |
| --- | --- | --- | --- |
| Cargo workspace 版本 | `rust/Cargo.toml` `[workspace.package].version` | `0.1.0` | `2.270101.1`；所有成员继承 |
| 10 个成员 crate | `version.workspace = true` | 已一致 | 不单独写死版本 |
| `Cargo.lock` | cargo 自动写入 workspace 成员版本 | 已跟踪（工作树有并行改动） | 版本变更后由 cargo 刷新并一并提交；release job 用 `--locked` |
| Git tag | 人工在 `main` 上创建 `V{version}` | 旧 tag 为 `V0.1.*`、`V1.261229.*` | `V2.270101.1`；workflow 断言 `tag == "V" + workspace_version` |
| Windows exe 文件/产品版本 | 新增 `build.rs`（`chiron-desktop`、`chiron-updater` 共享逻辑）从 `CARGO_PKG_VERSION` 生成 PE `VERSIONINFO` | 无 `build.rs`/资源 | 字符串 `2.270101.1`；数值字段按 §1.3 |
| NSIS / 控制面板“应用和功能” | `deploy/windows/installer.nsi` 的 `VIProductVersion`、`DisplayVersion`、`Name` | 旧 electron-builder NSIS | 数值 `2.27.101.1`，显示字符串 `2.270101.1`；升级后同步 HKCU uninstall 项 |
| UI 关于/版本 | 桌面注入 `env!("CARGO_PKG_VERSION")`（或通过 `chiron-update` 暴露只读构建信息）；Settings 页展示 | 当前 Settings 仅有主题/语言/账户类内容；无版本展示、无更新入口 | 新增只读“关于/更新”区块，显示版本、频道、安装路径（只读）、最近检查时间；手动“检查更新”按钮 |
| Release 清单 | CI 从 `cargo metadata`/workspace 版本生成并签名 | 无新清单 | `version`、`tag`、`channel`、base 版本、资产名/大小/hash |
| Release 标题/资产名 | tag/version 推导 | 旧 `Chiron-${version}-win-x64.exe`、`latest.yml` | `chiron-desktop-2.270101.1-win-x64-setup.exe`、`chiron-desktop-2.270101.1-win-x64-payload.zip`、`chiron-desktop-2.270101.2-win-x64-delta-from-2.270101.1.bin`、固定名 `chiron-update.json`（名字见 §5、§6） |
| CLI / 运行时 User-Agent | 使用编译期应用版本（如 `Chiron/2.270101.1`） | 各 crate 的 `env!("CARGO_PKG_VERSION")` 目前恰等于 workspace 版本 | 客户端 UA 改用统一的桌面/更新版本，不依赖各库的 package 版本 |

不做自动“写回源文件”：任何 `set-version`/改 `package.json` 的旧步骤不进入新发布链。发布前检查 tag、workspace 版本、安装包文件名、`VERSIONINFO`、NSIS DisplayVersion、清单 version 六者一致。

### 1.3 `V2.270101.1` 的 Windows 映射（必须显式定义）

Windows PE 的 `VS_FIXEDFILEINFO` 和 NSIS `VIProductVersion` 是 **4 个 16 位无符号整数**，每段必须 ≤ 65535；而本版本的第二段 `270101` 大于 65535，**不能**直接写 `2.270101.1.0`（会被截断或构建失败），也不能直接用作 MSI 的数值产品版本。这是旧“日期型四段版本”遗留到新 semver 方案时最容易踩的坑。

推荐把日期段拆开，保持可读且单调：

| 面 | `V2.270101.1` 的值 |
| --- | --- |
| Cargo / semver / 清单 `version` | `2.270101.1` |
| git tag | `V2.270101.1` |
| PE 字符串 `FileVersion` / `ProductVersion`、NSIS `VIAddVersionKey` | `2.270101.1` |
| PE 数值 `FILEVERSION` / `PRODUCTVERSION`、NSIS `VIProductVersion` | **`2.27.101.1`**（major=2，YY=27，MMDD=101，seq=1） |
| uninstall `DisplayVersion` | `2.270101.1` |
| 安装包 / payload 名 | 见 §1.2 |

规则：仅当 workspace 版本匹配 `^([0-9]+)\.([0-9]{2})([0-9]{2})([0-9]{2})\.([0-9]+)$` 时，数值版本映射为 `(major, YY, MMDD, seq)`，并要求每段 ≤ 65535、MMDD 为合法月日（或至少 0101–1231）、seq ≥ 1；不匹配就让 release job 失败，不静默猜。实现时把映射写成一个纯函数，单测覆盖 `2.270101.1 → (2,27,101,1)`、边界 `2.991231.65535` 和非法输入。未来如更换版本方案，再单独定义映射。

选择 NSIS 而非 MSI 也避免了 MSI 对数值版本更严格的三段/小字段限制；如果未来必须出 MSI，需要另行决定产品版本映射，不能直接把 Cargo 版本塞进 MSI。

### 1.4 比较、预发布、频道与回滚策略

- **比较唯一口径**：把当前版本（编译期）和清单 `version` 都按 semver 解析后比较；候选必须 `candidate > current` 才提示。相同、更小、无法解析、`app`/`os`/`arch`/`channel` 不匹配都返回“无可用更新/拒绝”，而不是降级安装。`V` 前缀不进入 semver。避免字符串比较（如 `2.270101.10` 与 `2.270101.9`）。
- **频道**：清单有 `channel`（首版仅 `stable`）。`stable` 客户端只接受 stable；GitHub 的 `prerelease` Release 不会被 `/releases/latest` 选中。`beta` 为保留频道：需要 GitHub Releases API 列出预发布并筛选（见 §5.2），首版不实现、配置里出现 `beta` 时退回 stable 并记日志。不要用 tag 名字猜预发布，用 GitHub 的 `prerelease` 标志 + 清单 `channel` 双重约束。从 beta 切回 stable 时，如 stable 版本号不高于当前 beta，正确行为是**不提示**，直到 stable 追上；不能为此放开降级。
- **应用级回滚**：自动升级失败（下载/验签/staging/替换/新版本启动健康检查）时，更新器恢复旧文件并重启旧版本；这是本地事务回滚，不参与“找旧版本”的下载。回滚后记录“该目标版本升级失败”，不要在同一版本上循环自动重试；用户可手动重试。发布坏版本时应发布更高的修复版本，而不是把 `latest` 指回旧版本（客户端本来也不会接受更小版本）。自动流程**不提供**任意版本降级；降级只能由用户手动卸载并重装旧包（旧包仍是历史 GitHub Release 中的已签名资产），或未来做专门的离线恢复命令。
- **防清单重放**：旧清单即使签名有效，也只能指向 `≤ current` 的版本而被拒绝；如要防“用旧但更高的清单延迟升级”，可把“已见最高版本”写入本地状态并在验签后拒绝低于它的清单；首版至少保存最后检查结果，不把 `published_at` 单独当安全边界（本机时钟不可信）。不因清单 `published_at` 过期而拒绝更新，避免离线/时钟不准造成更新永久失败。
- **预发布 tag 命名**：若将来出 `V2.270101.2-rc.1`，Cargo 使用同串 semver 预发布；必须打 `prerelease: true`、上传带 `channel: "beta"` 的清单，走 beta 客户端；首版不产生也不消费预发布。
- **数据层回滚边界**：自动回滚只保证二进制文件；如果新版本启动时已经执行了不可逆的 SQLite 迁移，旧二进制可能因 schema 版本更高而打不开（`migrate` 对高版本返回 `UnsupportedSchema`）。因此：首版 `2.270101.1` 无前序生产数据可迁移；后续版本若提高 `SCHEMA_VERSION`，必须要么保证兼容读取/迁移可逆，要么在替换前用 SQLite 备份 API 快照数据并在回滚时一并恢复，要么明示该版本不支持“新版本启动后”的自动回滚。默认建议：自动回滚覆盖“新版本尚未成功启动/未写数据”的阶段；DB schema 变化时先做一致性快照（见 §5.4、§9）。

---

## 2. 安装包与安装形态

### 2.1 选型

| 候选 | 结论 | 理由 |
| --- | --- | --- |
| **NSIS 3.x（纯脚本，不用 electron-builder）** | **推荐** | Windows runner 与本地都能取得 `makensis`（当前本机已在 PATH）；支持每用户安装、无需管理员、静默参数、快捷方式和 HKCU 卸载登记；旧链也用它，团队熟悉；不引入 MSI 的版本限制 |
| WiX / MSI | 备选，首版不采用 | 企业 GPO 分发有价值，但需要额外工具链、MSI 的数值版本限制使 `270101` 需要另行映射，且自定义增量仍要额外的 updater；首版单机场景收益不足 |
| 自研 Rust 安装器 | 不采用（首版） | 需要自己处理 UAC/卸载登记/快捷方式/占用/回滚/杀软误报，风险高于 NSIS；更新应用器由 Rust 做即可，不必把安装器也 Rust 化 |
| 旧 electron-builder NSIS | 不采用 | 绑定 Electron/Node 旧栈；只参考其 `oneClick: false / perMachine: false` 与目录行为 |

选择 NSIS 还因为**更新不重新跑安装包**：首次安装/卸载由 NSIS 处理，日常更新由 `chiron-updater.exe` 对安装树做事务替换（§5）。因此 NSIS 的内置差分/blockmap 能力不是本项目依赖。

### 2.2 每用户安装、路径与内容

- 安装范围：**每用户**、`RequestExecutionLevel user`、`SetShellVarContext current`，不写 `HKLM`、不创建服务、不需要管理员权限。默认安装根：`%LOCALAPPDATA%\Programs\Chiron Desktop`（与旧 Electron 的默认 `%LOCALAPPDATA%\Programs\Chiron` 区分，避免两个 NSIS 互删文件）。首版不提供“更改安装目录”：更新器从当前 exe 位置推导安装根，固定路径能减少自更新/回滚/权限分支；若未来要支持自定义目录，必须把它记录为安装上下文并让更新器校验，不能变成 `config.json` 可任意指定的路径。
- 安装内容（以最终发布树为准）：`chiron-desktop.exe`、`chiron-updater.exe`、`LICENSE`、`THIRD_PARTY_NOTICES.md`、公开证书 `chiron-release-codesign.cer`（便于用户选择导入，不自动导入）。当前 Rust 桌面是单 exe，没有需要随包的 Node/Python/Go/Playwright/Watched 二进制；若为兼容旧数据需要额外组件，另行评审。
- 快捷方式：开始菜单“Chiron”（必需）；桌面快捷方式可选，默认创建与否由安装器 UI 决定；**不创建开机自启**，不创建计划任务、服务或后台守护进程。更新检查只随应用启动发生（§5.2）。托盘等属于后续功能。
- 内嵌网关：保持当前设计——`chiron-desktop.exe` 启动时在进程内起 Tokio runtime 和仅回环的网关/存储，不使用 Windows 服务、不拉起 PostgreSQL/Redis/Python/Go，不开防火墙端口。安装器不需要注册服务或端口规则；卸载只需结束应用进程、删除安装树和快捷方式。
- 卸载：NSIS 生成的 `uninstall.exe` 随首次安装存在；它删除安装目录、开始菜单/桌面快捷方式、HKCU 卸载项；升级后如果卸载逻辑不变，旧 uninstaller 仍能删除整个安装目录即可（卸载器不要求更新版本）。卸载时需要提示并关闭正在运行的 Chiron，避免占用导致残留；若无法关闭则中止并给出手动步骤。
- 旧 Electron NSIS 的 `oneClick: false / perMachine: false / allowToChangeInstallationDirectory: true` 只作为参考；新安装器采用固定路径、更少选项、无管理员。

### 2.3 首次安装、升级、旧版本并存

- **首次安装**：`chiron-desktop-2.270101.1-win-x64-setup.exe`（NSIS）安装到新目录，写 HKCU 卸载项和快捷方式；不触碰旧 Electron 的 `%LOCALAPPDATA%\Programs\Chiron` 与 `%APPDATA%\Chiron\local`。安装器检测到旧 Electron 安装（旧卸载登记/HKCU 项）时，建议先提示并运行旧版卸载器（保留旧用户数据），成功后再继续安装；如果旧卸载失败或旧应用仍运行，停止并指引用户手动卸载，不继续混装。首版可先要求用户手动卸载旧版，再安装新版，但必须写进发布说明。
- 同一时间只允许一个新版安装器实例；应用侧已有 `chiron-desktop` 单实例锁（[main.rs](../rust/crates/chiron-desktop/src/main.rs)、[single_instance.rs](../rust/crates/chiron-platform/src/single_instance.rs)）。安装/升级/卸载前必须结束旧进程；更新器锁使用独立的 `chiron-updater` 名称（参考旧单实例测试的命名，不共用桌面锁）。
- 未来升级日常走更新器，不重复运行 NSIS。需要改变安装布局（新增依赖/快捷方式/服务）的版本在清单中标记 `requires_installer: true`，此时走“下载并验证完整 NSIS → 静默运行安装器”的兼容路径，并明确它不具备日常更新器的同类事务回滚（见 §5.4）。

### 2.4 旧数据目录（无需迁移，但安装/卸载必须“不破坏”）

当前 Rust 代码把 `config.json` 和 `chiron.db` 放在同一目录（`config.rs::data_dir_for` 取 config 路径父目录；`runtime.rs` 的 `STORE_FILE_NAME = "chiron.db"`），默认 `%APPDATA%\Chiron`。旧 Electron 的 `userData` 也是 `%APPDATA%\Chiron`，其设备配置也是同名 `config.json`，旧本地数据在 `%APPDATA%\Chiron\local`（见 [main.cjs](../frontend-vue/electron/main.cjs) 的 `dataDir` 注释与 `config.cjs`）。因此**两者共用 `%APPDATA%\Chiron\config.json` 是真实碰撞风险**：新版能读旧 JSON、保存时会重写掉旧的 `mode/apiUrl/shortcuts` 等键；旧版也会读到新版键。

建议（需要在实现时改 `config.rs` 的默认路径，属于代码任务）：

- 新版使用独立数据根，例如 `%APPDATA%\Chiron\v2\config.json`（数据仍随 config 父目录，保持现有 `data_dir_for` 语义）或另择 `%LOCALAPPDATA%\Chiron\data`。本文推荐至少把**新版 config/data 放到新目录**，例如 `%APPDATA%\Chiron\v2`，不迁移旧库、不读旧库。这样新旧可以并存，卸载新版不影响旧版数据。
- 无论是否换目录：安装器、更新器、卸载器都**不删除**旧 Electron 的 `%APPDATA%\Chiron`、`%APPDATA%\Chiron\local` 及旧安装目录；只操作新版自己的数据根（卸载时可选“同时删除新版用户数据”，默认不勾选；若要提供，也不得指向旧目录）。
- `CHIRON_CONFIG_PATH` / `CHIRON_DATA_DIR` 是现有 bootstrap 环境变量，保留给开发/运维定位配置；生产默认不依赖环境变量。它们可以指向任意目录，安装器不据此删数据。

### 2.5 自签名的现实风险与 WebView/依赖

- 自签名证书只证明“这个包由持有该私钥的人签出”，**不会**让 Microsoft SmartScreen 认识发布者。首次下载安装时仍可能看到“Windows 已保护你的电脑（未知发布者）”，用户需要“更多信息 → 仍要运行”；企业策略、杀软或下载信誉系统也可能拦截。导入证书到本机信任库可能改善 UAC/发布者显示，但**不保证消除 SmartScreen 警告**，声誉需要时间/使用量积累。对外公开分发如要减少首装摩擦，未来应评估 OV/EV 代码签名证书；当前自签方案应把“首次安装需用户确认风险”写入发布说明。
- 自签名证书有效期（见 §3）不影响带 RFC3161 时间戳的旧签名在过期后验证，但签名时间晚于证书过期则无效；必须在有效期内轮换并签新版本。
- **WebView/依赖**：Rust + GPUI 桌面是原生渲染，不依赖 WebView2/Electron/Chromium；当前 `chiron-desktop` 是单 exe，GPUI 资源编译进二进制。首版不需要随包 WebView2 Runtime、Node、CPython、Go 网关、Playwright，也不需要 PyInstaller/electron-builder。仍需在干净 Windows 10/11 x64 上验证 MSVC 运行时/系统 DLL 依赖（Rust MSVC CRT、DirectX/DirectWrite 等）；如发现缺失，优先静态链接 CRT 或按许可证随包运行库并在签名/清单中加入。未来若引入 WebView 组件，再单独评估 Evergreen/Fixed Version WebView2 的分发条款与离线安装，不应在首版预埋。

---

## 3. 证书生命周期与固定信任

### 3.1 证书规格与生成

- 维护一张项目自签**代码签名证书**：RSA 3072 位（或 4096，生成/验证速度与兼容性折中取 3072）、签名摘要 SHA-256；Subject 建议 `CN=Chiron Release Signing, O=Athenavi`（不含个人信息）；自签（Issuer = Subject）；KeyUsage 仅 `digitalSignature`；EKU 仅 Code Signing（`1.3.6.1.5.5.7.3.3`）；`NotBefore = now - 5min`（容忍时钟偏差），有效期建议 **5 年**（比旧脚本默认 3 年更少轮换负担；也可按组织策略用 3 年）。不要用于 TLS、加密或普通文档签名之外的用途。
- 在离线/受信机器上生成，参考 [new-codesign-cert.ps1](../scripts/new-codesign-cert.ps1) 的做法（`New-SelfSignedCertificate -Type CodeSigningCert -KeyAlgorithm RSA -KeyLength 3072 -HashAlgorithm SHA256 -KeyUsage DigitalSignature`），但需把 Subject、年限、导出格式、脚本位置按本方案调整；新生产证书**不要**沿用旧 Electron 的证书/私钥（新旧链隔离、便于分别退役）。
- 导出：带私钥的 `.pfx`（强随机密码，尽量用 AES-256 加密），公开的 `.cer`（DER）；PFX 与密码分离保存（密码管理器 + 受保护的 GitHub Environment Secret）。不要生成/打印 `password.txt` 到仓库目录；不要提交 `.pfx/.p12/.key`；在 `.gitignore` 和 gitleaks 规则中覆盖。
- 公开证书与指纹入库：将 `.cer` 放到建议路径 `rust/crates/chiron-update/trust/chiron-release-codesign.cer`；在 `chiron-update` 的 `trust.rs` 中用常量（如 `TRUST_ANCHOR_SHA256: [&str; N]`）固定**证书 DER 的 SHA-256**，并用包含 `include_bytes!` 的单测断言常量与嵌入证书一致。`.cer` 是公开信息，可入库；私钥永不入库。指纹用 SHA-256，不要用 SHA-1 thumbprint 作为信任依据（工具里显示 SHA-1 仅用于 `signtool /sha1` 选择本地证书）。也可以同时保留公钥 SPKI 哈希作为诊断，但信任判定以证书指纹为准。
- 固定的信任锚在 `chiron-update` 一处定义，主程序和更新器都链接同一 crate，避免两处漂移。**运行时不得从 `config.json`、环境变量、命令行或 GitHub 清单加载/扩展信任锚**；轮换时的多个锚只来自编译进二进制的白名单。

### 3.2 签名什么、用什么签

| 对象 | 签名方式 | 时机/顺序 |
| --- | --- | --- |
| `chiron-desktop.exe`、`chiron-updater.exe`、NSIS `setup.exe` | `signtool sign /fd sha256 /tr <RFC3161 URL> /td sha256`（SHA-256 + RFC3161 时间戳），使用同一个证书 | 二进制在**编译后、计算最终 hash 前**签名；安装器在 NSIS 打包后、计算 payload/清单 hash 前签名 |
| 更新清单（`chiron-update.json`） | 同一张证书私钥的 RSA PKCS#1 v1.5 + SHA-256 分离签名，签 `"chiron-update-manifest-v1:" || payload_bytes`；清单外层为信封 `{format, payload_base64, signature_base64}`；运行时用内嵌证书公钥验签 | 所有 payload/delta/installer 最终字节、大小、SHA-256 都确定后再生成并签名 |
| payload、delta、全量安装包 | **不单独做 Authenticode**（它们是数据资产）；其大小与 SHA-256 放进已签名清单；全量安装包本身也有 Authenticode 供用户手工安装时由 Windows 校验 | 先生成最终字节，再计算 hash，再签名清单；上传顺序：payload/delta/installer 在前，清单最后 |

- **为何同证书签清单**：满足“更新器只信任该证书”；只需一份信任锚/一份私钥/一套轮换。自定义信封只覆盖清单字节，不依赖 X.509 信任链或证书吊销检查。备选方案是用独立 Ed25519 更新密钥（仓库旧实现），它在 Rust 中实现更简单、也是成熟路径，但会引入第二信任锚和额外 Secret/轮换流程；除非同证书方案在实现上遇到无法接受的阻碍，不采用。另一个备选是标准 CMS/PKCS#7 分离签名（同证书）；容器更大、依赖更多，本项目不需要外部互操作，故不首选。
- **不沿用旧 sign-windows.ps1 的“Auto 无证书跳过”行为做发布门禁**：该脚本的 Auto 模式适合开发，发布 job 必须使用 `-Mode Sign`/`-Mode Verify` 等无证书即失败的语义；不要让“没有 secret 所以跳过签名”产出未签名 Release。
- **签名顺序的硬约束**：先签二进制/安装器，再做 payload/清单和 hash；不要把签名留在 hash/清单生成之后。旧 [sign-windows.ps1](../scripts/sign-windows.ps1) 已经提醒事后补签会让 `latest.yml` 的 hash 失效；新流水线用“清单最后生成”从根上消除该问题。
- 建议的新脚本/参数（实现时）：`scripts/sign-release.ps1`（或复用改造 [sign-windows.ps1](../scripts/sign-windows.ps1)）负责导入 PFX、用本地证书指纹选择签名、调用 signtool、验证签名与时间戳；清单签名由一个小型 Rust/xtask 或 PowerShell/.NET 工具完成，输入是 payload 字节和证书私钥。CI 中把 PFX 导入 `Cert:\CurrentUser\My` 后尽量用 `/sha1 <thumbprint>` 引用，避免把密码放在命令行参数里；密码只经环境/Secret 读取，步骤结束在 `finally` 中清理证书和临时 PFX。

### 3.3 私钥存放与 CI 使用

- GitHub Actions 侧：把 PFX 的 base64 和密码分别放入 **受保护的 Environment（建议名 `release`，要求人工审批）** 的 Secrets，例如 `CHIRON_RELEASE_PFX_BASE64`、`CHIRON_RELEASE_PFX_PASSWORD`。不要复用旧的 `WIN_CSC_LINK`/`WIN_CSC_KEY_PASSWORD`：旧 `desktop.yml` 在过渡期仍可能需要它们，新旧证书/流程混用会互相覆盖或造成误签。若组织决定新旧共用同一张证书，再显式统一命名并同步迁移旧链，不能两处各配一份不同证书却用同名 Secret。
- 本地/离线安全位置：PFX 与密码放在离线密码管理器/受信机器的 ACL 受控目录（不放仓库、不共享网盘）；本地签名仅通过临时环境变量或交互式安全输入提供密码，用后清理。GitHub Environment Secret 不是唯一副本，否则 Secret 丢失/仓库不可用时无法补签；但副本不得泄露。
- 仓库权限：正式 tag 只能由维护者在 `main` 上创建；`release` Environment 配置 required reviewers；workflow 的 `GITHUB_TOKEN` 权限最小化（build job `contents: read`，只有发布 job `contents: write`）；避免 `pull_request_target` 或 fork PR 触碰签名 secrets；限制谁可改 `.github/workflows/**` 和 release 脚本（分支保护/CODEOWNERS，必要时 environment 审批）。私有密钥永远不会进入 PR 构建步骤：PR 只跑不带 secret 的单元/无签名构建。
- 轮换/丢失应急见 §3.5。`release` 环境的人工审批也覆盖“是否把草稿公开”。

### 3.4 下载与签名验证

- **自动更新的主信任链**（不依赖 Windows 证书存储）：
  1. 用编译期固定的证书公钥验证 `chiron-update.json` 信封签名（先验证签名，再解析 payload；限制清单大小/JSON 深度，拒绝重复/未知字段或按白名单解析）。
  2. 解析出的清单必须 app/os/arch/channel/schema 匹配，版本严格大于当前，资产名通过白名单校验，URL 只由固定仓库 + tag + 资产名拼出。
  3. 每个下载资产先写 `.part`，按清单校验长度与 SHA-256，全部通过后原子改名为最终文件；再用于 staging。任何 hash/size/签名不符都删除并拒绝执行。
  4. delta 只针对清单中声明的 base 版本与 base 文件 hash；先在 staging 副本上应用并验证重建文件的目标 SHA-256；不匹配则整包回退 full（不碰安装目录）。
  5. 更新器在替换前重新验证已 staging 文件的大小/SHA-256，并再次验证 plan 引用的清单签名（不信任父进程传入的未经验证的文件清单）。
  6. Authenticode：CI 必须验证每个 exe 的签名/时间戳/固定证书指纹；运行时在 `WinVerifyTrust` 可用时可将“固定证书指纹匹配”作为加分/可选检查，但**不作为自动更新的唯一门禁**，否则没导入证书的用户无法自动更新。用户手动运行全量安装包时，由 Windows 自己决定是否信任（自签证书通常显示未知发布者）；用户导入证书可改善体验。若产品决定强制运行时 WinVerifyTrust，则必须把 §3.6 作为更新前置步骤并在失败时给可操作 UI。
- 这套信任链下，TLS 失效/中间人只能阻断下载或提供被拒绝的字节，不能伪造更新；GitHub Release 资产被替换/删除也会导致清单 hash 不匹配或被重新签名的新版本取代（签名私钥保护是最后一道门）。不要把“GitHub 账号有写权限”当作可发布恶意更新的充分条件。
- **为什么不用 Ed25519 作为首要清单签名**：旧 [update-pubkey.cjs](../frontend-vue/electron/update-pubkey.cjs) 的 Ed25519 设计简单且经过旧链使用，但会多一个长期信任锚；本次要求“更新器只信任该证书”，同证书 RSA 签名能满足。若纯 Rust RSA 验签/证书解析实现被评估为过高成本，再把它作为备选并同时固定两把公钥（仍不可在运行时配置）。
- 防降级/防伪造：见 §1.4；另外更新器自身和安装器都在固定信任链内，不运行清单之外的任意 URL 或任意本地计划。禁止从环境变量覆盖仓库/公钥/安装根（旧 Electron 的 `CHIRON_UPDATE_REPO`、`CHIRON_UPDATE_PUBKEY` 模式**不要**移植到生产版；测试通过依赖注入/测试构建，不通过生产环境变量）。

### 3.5 轮换、丢失与泄露应急

- **正常轮换（证书/密钥仍安全）**：
  1. 离线生成新证书并生成新指纹；在源码信任列表中加入新指纹（建议保留旧+新两个锚），用**旧证书**签名发布一个“桥接版本”；客户端更新到桥接版本后同时信任两者。
  2. 后续版本改用新证书签名；确认足够用户已升级后，再发一个仅含新锚的版本移除旧锚。
  3. 新证书的 Authenticode 验签在用户的 Windows 信任库中仍可能需要用户导入（若依赖 WinVerifyTrust）；本方案的主更新链不依赖 OS 存储，因此换锚不需要用户重装根证书。旧客户端（未升级到桥接）只认旧锚，会拒绝新证书签名的更新，只能手动安装新版本。
- **有效期到期**：到期前完成上述轮换；旧签名带可信时间戳仍能证明签名时的有效性（Windows 对时间戳过的过期证书也通常接受）。不要在过期后继续用同一证书签新包。
- **私钥丢失/不可用**：无法再用当前锚签任何新版本；已安装的客户端无法通过正常更新切换到新锚（它们不认识新证书），必须通过发布页/其他可信渠道让用户**手动下载并安装**由新证书签名的完整安装包，之后新的自动更新链才恢复。这也说明离线备份和受控保管的重要性。
- **私钥泄露/疑似泄露**：立即停止用该密钥签名、撤下未发布草稿、发布安全公告；自签证书没有可用的 CA 吊销/CRL 机制，已信任旧锚的客户端无法被远程“取消信任”。应急路径是：生成新信任锚、手动分发新安装包（用户需重新确认来源），并告知旧版本不再可信；同时评估受影响范围、轮换 CI 中可能泄露的 Secret。不要把“移除旧锚的更新”当成能自动保护尚未升级客户端的措施（攻击者持旧密钥仍可给它们签包）。
- **GitHub Secret 泄露/滥用**：轮换 Secret 和证书；检查 workflow/环境审批和 tag 权限，避免未授权 Release；开启仓库审计。签名流程应只接受正式 tag/main 分支且经过环境审批。

### 3.6 用户需要做的信任导入步骤（本方案下为可选）

如果按推荐方案（自动更新链只依赖固定证书验签，不要求 WinVerifyTrust），用户**不需要**导入证书即可接收应用内更新；首次运行安装包仍可能看到 SmartScreen“未知发布者”提示，需要“更多信息 → 仍要运行”（或在企业策略允许下安装）。

如需让 Windows 自身把发布者视为受信（例如减少 UAC/发布者提示，或产品决定改用 WinVerifyTrust 作为门禁），每用户（无需管理员）导入公开证书：

1. 从仓库 `rust/crates/chiron-update/trust/chiron-release-codesign.cer` 或 Release 资产取得公开 `.cer`（不要从第三方转存下载；先核对来源/公布指纹）。
2. 图形方式：双击 `.cer` → 安装证书 → 当前用户 → “将所有的证书都放入下列存储” → 受信任的根证书颁发机构 → 完成；再重复一次，选择“受信任的发布者”。或在 PowerShell 中（普通用户即可）：
   ```powershell
   Import-Certificate -FilePath .\chiron-release-codesign.cer -CertStoreLocation Cert:\CurrentUser\Root
   Import-Certificate -FilePath .\chiron-release-codesign.cer -CertStoreLocation Cert:\CurrentUser\TrustedPublisher
   ```
3. 核对指纹为仓库中公布的 SHA-256（证书的 SHA-256，不是 SHA-1）；若不一致不要导入。
4. 移除（可选，且需确认没有依赖该锚的版本在更新）：`Get-ChildItem Cert:\CurrentUser\Root, Cert:\CurrentUser\TrustedPublisher | Where-Object Thumbprint -eq <SHA1>` 后删除对应证书，或通过 certmgr.msc 删除。安装器/更新器**不自动**把证书加入系统信任库；若未来提供“帮助我信任发布者”按钮，也必须显式征求用户同意并解释影响。

采用 WinVerifyTrust 作为强制门禁的备选下，以上导入就是需要的步骤；未导入时更新器应给出“证书未受信，请导入/或选择手动安装”的明确错误，而不是把签名错误静默当网络失败。即使导入，SmartScreen 仍可能警告（见 §2.5）。

---

## 4. 统一配置模型（最少环境变量）

### 4.1 分层与原则

把“更新配置”拆成三层，只有中间一层是运行时动态的；对外部调用者看起来仍是一个 `ResolvedUpdateConfig`：

| 层 | 内容 | 来源 | 可变性 |
| --- | --- | --- | --- |
| `BuildTrust`（编译期） | 固定 GitHub 仓库与域名、清单地址模板/资产名策略、允许的重定向主机、证书 SHA-256 信任列表、允许的签名/哈希算法、清单/计划/delta 格式版本、安装根策略、资产名/路径校验规则、大小上限、**必须用户确认**、禁止降级 | 源码常量 + 入库 `.cer`（`trust.rs`）；测试断言 | 不可由运行时配置/环境/清单扩展；改动必须走代码评审与发版 |
| `InstallContext`（安装/运行期只读） | 当前版本（编译期常量）、当前 exe/安装根（从当前进程位置和安装登记推导）、机器架构/OS、staging 根、升级状态文件、已安装文件基线 | 进程与安装器/更新器写入的本地状态 | 只读派生；不从 `config.json` 读取安装根/版本 |
| `UpdatePrefs`（动态偏好） | 启动是否检查、频道、检查冷却、下载策略（首版仅确认）、网络超时/重试/并发上限、缓存保留/清理参数 | `config.json` 的 `updates` 段；默认值编译在代码里；后续可由受信后台配置覆盖非安全项 | 用户可改、校验/钳制；不能影响信任锚、URL 主机、安装根、用户确认、降级规则 |

解释：
- 生产版不需要 `CHIRON_UPDATE_REPO`、`CHIRON_UPDATE_CHANNEL`、`CHIRON_UPDATE_PUBKEY`、`CHIRON_INCREMENTAL_*` 之类环境变量。旧 Electron 的 `CHIRON_UPDATE_REPO`、`CHIRON_UPDATE_PUBKEY`（且需要额外 allow 开关）不得出现在新桌面/更新器中。
- 只保留既有 bootstrap：`CHIRON_CONFIG_PATH`、`CHIRON_DATA_DIR`（定位配置文件/数据目录，主要在开发、测试和便携场景）；以及 **CI/签名侧** 的私钥引用（GitHub Secrets 暴露为 job 环境，仅签名步骤使用）。Provider API key 的环境变量引用属于既有产品模型，不在本更新设计中扩展。
- 运行时动态配置的来源在单机版就是本机 `config.json`。如果未来有团队后端/管理后台下发更新策略，它只能是 `UpdatePrefs` 的受信覆盖层（同样校验、钳制），不能覆盖 `BuildTrust`/`InstallContext`；首版不引入后端依赖，不新增网络调用。
- 将 `BuildTrust` 和 `InstallContext` 也放进同一个只读的“生效配置”结构并可在诊断/关于页只读显示，避免“仓库/证书/路径是哪来的”靠环境变量猜；但网页/UI 不提供修改入口。

### 4.2 配置字段

沿用现有 `config.json` 的 snake_case 和 `#[serde(default)]` 风格。示例（仅示意新增段；现有 `api_base_url`、`request_timeout_secs` 保持不变）：

```json
{
  "api_base_url": "http://127.0.0.1:8000",
  "request_timeout_secs": 30,
  "updates": {
    "check_on_startup": true,
    "channel": "stable",
    "download_policy": "confirm",
    "check_cooldown_minutes": 0,
    "network": {
      "connect_timeout_secs": 10,
      "response_timeout_secs": 30,
      "max_retries": 2,
      "parallel_downloads": 1
    },
    "cache": {
      "keep_version_dirs": 1,
      "max_staging_age_hours": 24
    }
  }
}
```

| 字段 | 层 | 默认 | 允许值/处理 | 说明 |
| --- | --- | --- | --- | --- |
| `repo`、`api_base_url`、`manifest_asset` | 编译期 | `Athenavi/chiron`、`https://api.github.com/repos/Athenavi/chiron`、`chiron-update.json` | 不可配置 | 若出现在配置里也忽略/拒绝；不构成 URL 输入 |
| `trust_anchor_sha256` 列表 | 编译期 | 当前证书 DER 的 SHA-256（轮换时可为旧+新） | 不可配置 | 更新器/主程序共享；证书文件嵌入并通过测试核对 |
| `allowed_hosts`、签名算法、哈希算法、格式版本、资产名规则 | 编译期 | `github.com`、`api.github.com`、`objects.githubusercontent.com`、`release-assets.githubusercontent.com` 等 GitHub 控制域；SHA-256；`chrdelta-v1`；清单/计划 schema | 不可配置；清单只能引用符合规则的资产名 | 防止被篡改的清单把下载指向任意 URL |
| `check_on_startup` | 动态 | `true` | bool；值非法回默认并日志 | 关闭后仍可在设置页手动检查 |
| `channel` | 动态 | `stable` | `stable`；`beta` 为保留，首版不支持时回退 stable 并日志 | 校验清单 channel/Release prerelease；与安全无关 |
| `download_policy` | 动态（受限） | `confirm` | 首版只接受 `confirm`；其他值回退 `confirm` 并日志 | **下载/安装需用户确认是产品不变量**，动态配置不能改成静默安装；未来若允许自动下载，也应保留切换版本/安装的确认 |
| `check_cooldown_minutes` | 动态 | `0` | 整数 0–1440；0 表示每次启动都可检查；手动检查不受限 | 防重复启动/网络抖动；默认按“启动时检查” |
| `network.connect_timeout_secs` | 动态（高级） | 10 | 5–30 | 超时上限防止挂死；UI 不暴露高级项 |
| `network.response_timeout_secs` | 动态（高级） | 30 | 15–300（整体尝试上限） | 大文件分段读取；不无限等待 |
| `network.max_retries` | 动态（高级） | 2 | 0–3（仅 5xx/429/传输中断重试；404/403 不重试） | 429 尊重 `Retry-After`，总时长受整体超时约束 |
| `network.parallel_downloads` | 动态（高级） | 1 | 1–4；首版实现单连接也接受此键 | 降低 GitHub/CDN 压力和用户带宽竞争 |
| `cache.keep_version_dirs` | 动态（高级） | 1 | 1–3 | 更新缓存目录清理策略；首版至少保留当前任务 |
| `cache.max_staging_age_hours` | 动态（高级） | 24 | 1–168 | 启动时清理超龄未引用 staging/partial |
| 版本、tag、install root、staging root、可执行文件名 | 只读派生/编译期 | `CARGO_PKG_VERSION`、`%LOCALAPPDATA%\Programs\Chiron Desktop`、`%LOCALAPPDATA%\Chiron\updates` | 不从配置读取 | 防止配置把更新写到任意目录 |
| PFX/密码、清单签名私钥 | 仅 CI/本地签名 | GitHub Environment Secret / 本机安全存储 | 客户端不存在 | 绝不下发到桌面端，不写日志 |

行为：`config.json` 缺失/损坏时沿用现有容错（坏 JSON 改名备份并回默认）；`updates` 缺失用默认；单项非法只回退该项并记日志，不让整个应用无法启动。写入沿用临时文件 + fsync + rename 的原子方式；设置页/后台只通过桌面配置服务修改 `UpdatePrefs`。UI 第一版暴露 `check_on_startup`、`channel`（若未实现 beta 则只显示 stable）和手动“检查更新”；高级网络/缓存项仅从文件读取，不占用设置界面。

---

## 5. 更新器设计

### 5.1 进程与模块边界

| 组件 | 职责 | 不做什么 |
| --- | --- | --- |
| `chiron-update`（新工作区 crate，lib） | 清单模型/严格校验、固定信任锚验签、版本比较、GitHub 下载、超时/重试/限流、SHA-256 校验、delta 应用、staging/plan 生成、更新状态机与本地状态、`UpdatePrefs` | 不替换正在运行的 exe，不弹 UI，不信任配置/环境给的 URL/锚 |
| `chiron-desktop`（现有应用） | 启动后异步触发检查；Settings/关于页状态；更新提示/确认；下载与进度；错误呈现；调用外部更新器；成功后展示结果/关闭 | 不在自身运行时替换自己的安装目录 |
| `chiron-updater.exe`（新 bin，链接同一 `chiron-update` lib） | 脱离主进程运行；校验 plan 与已 staging 文件、等待旧进程退出、备份、逐文件替换/删除、失败回滚、更新安装元数据、重启/健康确认、写结果与日志 | 不联网、不读远程清单、不下载、不处理 UI/网络策略 |
| NSIS 安装器 | 首次安装/卸载/边界情况下的人工重装；`requires_installer` 的完整升级路径 | 不承担日常增量/差异更新 |

为什么不是单个进程内更新：Windows 无法可靠替换正在运行的 exe。让更新器作为安装目录中的独立 exe 是必须的；把下载/验签/规划放在主程序库中则能复用现有 Tokio runtime、GPUI 进度 UI 与网络栈，并让更新器保持最小、离线、易测。更新器本身也会被更新：运行时从 staging 目录的副本执行，不锁定安装目录中的 `chiron-updater.exe`；首版建议用**当前安装版本**的更新器执行本次替换，下一次升级再使用新版更新器（也可评估用已验证的新更新器，但需保证旧 plan 格式兼容）。更新器文件名/路径固定在安装清单内。

### 5.2 启动检查与频道

- 触发：桌面单实例锁取得、窗口创建后，由 `chiron-desktop` 启动一个非阻塞异步任务；不等待网络、不把更新检查放在内嵌网关就绪之前。`check_on_startup=false` 时不自动检查。每次启动最多一个检查；同一进程内多个入口（设置页手动、定时器）single-flight 去重。`check_cooldown_minutes` 跨启动生效（存本地状态），默认 0。
- stable 检查：`GET https://github.com/Athenavi/chiron/releases/latest/download/chiron-update.json`（用固定仓库模板；GitHub 会将 `/releases/latest` 重定向到非草稿、非预发布的最新 Release）。该 URL 不消耗 GitHub REST API 配额，且不需要 token/登录。读取信封（建议上限：清单 256 KiB–1 MiB 级别，远低于实际所需）→ 验签 → 解析。若 404/403 等表示暂无发布/网络/CDN 问题：启动检查静默失败，手动检查显示可操作错误。
- beta（保留/后续）：通过 `GET https://api.github.com/repos/Athenavi/chiron/releases?per_page=20` 列出非草稿、`prerelease=true` 的 Release，按 semver 选最高，再用该 tag 的固定下载 URL 取 manifest，验证清单 `channel=beta`。未认证 REST API 有速率限制（公开口径约 60 次/小时/IP，以 GitHub 当前文档为准）；因此只在 beta 频道使用，缓存 ETag/Last-Modified，失败不阻塞 stable，不在客户端放 PAT。beta 的清单同样必须由固定证书签名；不能因为 API 返回了资产 URL 就信任其内容。首版不实现 beta。
- 重定向与主机：只允许从 `github.com` 跳到 GitHub Release 资产 CDN（`objects.githubusercontent.com`、`release-assets.githubusercontent.com` 等编译期白名单）；最终 URL 主机不在白名单则拒绝。资产 URL 永远由 `固定仓库 + 已验签的 tag + 已校验资产名` 构造，不直接使用清单中的任意完整 URL。TLS 使用系统信任库/代理设置（`reqwest` 结合 native roots/system proxy 方案需在真实公司代理环境验证；不把 `HTTP_PROXY` 作为唯一机制，也不新增更新专用环境变量）。
- 状态机（示意）：`Idle → Checking → (UpToDate | Available | Error) → Available`；用户确认后 `Downloading → Verifying → Staging → Ready`；用户确认安装后 `Applying → Restarting → Idle`（或 `Failed/RolledBack/Suppressed`）。启动检查失败不进入错误弹窗；用户手动检查/下载失败才显示明确的“离线/限流/校验失败/磁盘不足”等文案。`Available` 时不自动下载；`Ready` 时不自动安装，仍由用户确认（“现在安装并重启”/“稍后”）。

### 5.3 下载、校验与 staging

- 目录：`%LOCALAPPDATA%\Chiron\updates\`（不属于安装目录、不放进 Roaming）。每次目标版本一个子目录（版本号经严格字符集校验，防路径注入）：`<version>/staging/`、`<version>/downloads/`、`<version>/plan.json`、`<version>/result.json`、`<version>/updater.log`，以及旧的 `.part`/备份/清理标记。更新器副本放在版本目录中执行（如 `chiron-updater-<pid>-<nonce>.exe`，避免上次残留占用同名文件；旧实现已有此经验）。安装目录内的 `updates` 不被使用。
- 下载：按需下载 delta 或 full payload（以及仅在必要时 full installer）。先写 `.part`，校验精确的 `Content-Length`/声明的 `size` 与清单 SHA-256；流式 hash，避免把整个 payload 读入内存；超时包括连接/首字节/读取间隔/总时长；重试只针对可重试错误，退避并尊重 `Retry-After`。首版可不做跨进程断点续传（失败重来或本次运行内续传）；不支持 Range 并发。并行下载上限来自配置但首版默认 1，避免 GitHub 压力和限流。下载成功后才 rename 为正式文件；任何校验失败删除 `.part`。
- 磁盘：开始前估计 staging + backup 所需空间（至少目标安装体积 × 2 再加余量），不足时明确报错且不改安装目录；staging/备份磁盘是 `%LOCALAPPDATA%` 所在卷，安装根如跨卷需分别检查（默认同卷）。清理超龄、无活动任务的版本目录/缓存；永远保留当前正在应用的任务目录。
- 离线：启动检查在 DNS/连接失败时静默结束（日志 debug），不弹“更新失败”。用户手动检查时区分“无网络/超时/HTTP 状态/hash/签名错误”并给出下一步；下载中断可重试。更新检查绝不在没有网络时阻塞窗口或显示模态框。
- 并发：桌面端单实例保证只有一个 UI 进程；更新任务在进程内 single-flight，且用文件锁/状态防止两个 updater 同时应用。下载/应用期间再次点击检查不会另起任务；若发现 `updater.lock` 或存在 `Applying` 状态，新启动的应用应提示“正在完成更新”并退出/等待，避免与更新器争用（参考旧 Electron 的行为，但用新的更新器锁名与超时清理策略，不盲信陈旧 PID）。更新器锁需记录 PID/启动时间/版本，陈旧锁在确认持有者已死亡或超窗后清理。
- 校验顺序与错误语义：清单验签（固定锚）→ 结构/app/channel/版本 → 资产 hash/size → delta 重建目标 hash → staging 清单 → 更新器再校验 → 应用。任何一步不清都 fail-closed；绝不以“哈希字段缺失/为空则跳过”的方式放行（旧实现曾修过的漏洞不要重犯）。

### 5.4 安装器启动、替换、失败与回滚

**日常更新（payload/delta）的完整流程**

1. `chiron-desktop` 在后台下载并校验资产；必要时把 delta 应用到 `staging/` 中（基于当前安装文件的新副本，绝不在原地改）；生成目标文件全集、删除列表（仅删除旧基线拥有且新清单不再包含的文件；不删除安装目录里未知的用户文件）、`plan.json`，其中带清单信封、目标版本、当前版本、文件 hash、安装根、启动参数等。
2. 主程序把**已安装版本自带**的 `chiron-updater.exe` 复制到版本目录（唯一名），带着 `--plan <path> --plan-sha256 <hex>` 启动；`plan` 的 hash 由父进程计算并传参，防止生成后被替换；然后主程序优雅关闭（单实例锁释放）。若启动更新器失败，清理副本、删除/标记 plan，UI 报错且不退出或退出后保留原版本。
3. 更新器取得锁（`updater.lock`，独立名称），等待主程序退出（按 PID/进程句柄，超时 60 秒以内可配置常量；若仍存活则中止且不碰安装目录）。重新验证 plan hash、清单签名/版本、安装根合法性（必须等于从当前环境推导的固定路径/登记位置，且不是 reparse point/符号链接逃逸）、每个 staged 文件的 size/SHA-256。
4. **备份**所有将被替换或删除的现有文件到版本目录的 `backup/`（保留相对路径；复制后校验 hash）。随后对每个文件“写同目录临时文件 → 校验 → 替换目标”。Windows 上优先 `ReplaceFileW`/`MoveFileEx` 等原子替换 API 或“删除目标后 rename”的明确顺序，并处理共享冲突重试；不要跨卷 rename。文件顺序可先替换主 exe 以外文件，再替换主 exe，更新器自身放最后（若清单包含其新版本且由外部副本执行）。删除旧版本多余文件仅限合法清单差集。
5. 任何备份/替换/删除失败：停止后续步骤，等待已派发任务结束，用 `backup/` 恢复已替换/删除的文件；恢复过程中如遇占用重试；回滚结果写入 `result.json`，保留备份供诊断。若回滚也失败，应用绝不启动新/旧任一版本，`result.json` 明确“需手动修复”，并保留恢复所需的完整备份与日志；下次启动检测到未完成事务时优先走恢复逻辑。
6. 成功后更新安装元数据（HKCU uninstall 的 DisplayVersion/InstallLocation 等；可由更新器写，或由新版本启动后自校准，二者选一并测试）；清理 staged 文件/旧版本目录但保留 `result.json` 到下次启动读取；启动新的 `chiron-desktop.exe`（保留原启动参数/工作目录/用户会话），并以短暂存活/就绪标记确认新版启动。
7. **健康确认与回滚**：建议新版本在窗口创建/进入事件循环后写一个“已就绪”标记（例如 `updates/<version>/healthy`，由主程序在 UI 可交互后写入，并带启动令牌防旧进程误写）；更新器等待该标记或进程稳定存活到超时。超时/启动进程立即失败 → 杀掉新进程（若在跑）→ 按第 5 步恢复备份 → 重新启动旧版本 → 记录“该版本升级失败”，由旧版本下次启动展示。更新器成功启动新版本并确认后写 `result.json`，清理备份/退出。
   - **DB 迁移边界**：健康标记若在 `ServiceRuntime::start`（打开并迁移 SQLite）之后才写，回滚二进制时数据可能已被新 schema 改写。首版必须遵守 §1.4：自动健康回滚只对未发生不可逆数据变更的升级承诺；如需对“迁移后启动失败”回滚，先做 DB 一致性快照并在回滚时恢复；否则不把这种版本标记为可自动回滚（清单 `allow_post_start_rollback=false` 或发布策略禁止不可逆迁移）。这一点在 UX 上要诚实，不能宣称任何情况下自动回滚都无损。
8. 结果消费：主程序启动时读取遗留的 `result.json`（成功/失败/回滚/再次重启失败）并只展示必要摘要；成功后清掉标记并提示版本号；失败/回滚则显示“已恢复到 <旧版本>，新版本未启用”，并给出重试/查看日志入口。更新器日志写入 `%LOCALAPPDATA%\Chiron\updates\...` 或统一日志目录，限制大小并轮转。

**全量回退**：delta 资产缺失/不匹配/重建 hash 失败/算法未知时，丢弃 staging 并走 full payload；已经下载的 full 必须重新按清单校验。full payload 走同一套 staging/备份/替换/健康确认/回滚，因此通常**不需要**重新运行 NSIS。清单声明 `requires_installer=true`（布局/服务/依赖变化）时，才下载并验证完整 NSIS 安装包（Authenticode + 清单 hash），退出应用后启动安装器静默/交互安装；该路径无法复用文件级事务回滚，需在清单/发布说明中标注，并要求人工可恢复。

**首次安装/手工修复**：NSIS 安装器是首次安装、卸载和极端修复的入口；它写入的安装树必须与 full payload 解压出的目标树逐文件一致（同一 CI 阶段生成），这样“先 NSIS 装旧版、后更新器升到新版”和“直接 NSIS 装新版”到达同一状态。安装器不参与 delta 应用。

### 5.5 并发、离线、限流、超时、磁盘与静默/手动边界

| 场景 | 行为 |
| --- | --- |
| 启动时无网络/DNS 失败/超时 | 检查静默失败，仅 debug/info 日志；窗口正常；不提示更新也不弹错误；用户可手动重试 |
| 启动时 GitHub 404（尚无发布） | 静默视为无更新；手动检查可提示“发布页暂无可用版本/清单” |
| 403/429/限流 | 启动检查静默，指数退避；展示给用户时说明可稍后再试；不在日志中打印带签名的完整下载 URL 查询串 |
| HTTP 5xx/传输截断 | 有限重试 + 退避；仍失败则下载失败/回退 full；`.part` 删除或保留供显式重试 |
| 用户关闭应用/取消 | 取消下载任务、清理临时文件；已 staging 未应用的目录留给下次清理；不启动更新器 |
| 下载/应用并发 | 单实例 + 文件锁保证一个任务；检测到正在更新则等待/提示；不并行启动两个 updater |
| 磁盘不足 | 预检失败即停止，保留旧安装；给出需要空间大小；不删除用户数据；清理超龄缓存后再试 |
| 文件被占用/杀软拦截 | 更新器有限重试；仍失败则回滚并报错；下次启动仍用旧版本；不强行覆盖/删除 |
| 断电/崩溃 | 每次应用有 journal/阶段标记；下次启动检测未完成事务，优先回滚到完整旧状态，再继续启动；备份必须可恢复 |
| 用户未确认 | 只可自动检查，绝不自动下载/安装；`download_policy` 首版仅 `confirm` |
| 手动模式 | Settings 提供“检查更新”；发现更新后展示版本、说明、大小（增量/全量）与确认按钮；`check_on_startup=false` 时仍然可用 |
| 安装结果 | 更新器写机器可读 `result.json`；UI 用用户语言展示成功/失败/已回滚；日志脱敏 |

### 5.6 日志脱敏

- 记录：版本/频道/阶段/耗时/字节数/错误码/清单 hash 前缀/资产名/HTTP 状态；不记录私钥、PFX、密码、GitHub token（客户端根本没有）、用户数据路径中的敏感片段（可记录相对路径或仅版本目录）、带签名的 CDN 查询参数、请求头全文。完整 URL 若含 query，先去掉 query 或只保留 host+path；错误文本来自网络时做长度截断和转义。
- 日志位置：更新日志在 `%LOCALAPPDATA%\Chiron\updates\<version>\updater.log`/统一应用日志目录；轮转与大小上限；用户可打包诊断时只带版本、阶段、错误码与 hash，不带凭据。
- 不新增“更新调试环境变量”；排障开关如果需要，应是仅开发构建的编译期 feature 或 `config.json` 中经校验的高级项，发布版不能通过环境变量把信任锚/仓库指向本地/第三方。

### 5.7 依赖评估

| 依赖/方案 | 结论 | 原因 |
| --- | --- | --- |
| `self_update` crate | **不采用** | 面向自替换单 exe/GitHub zip，缺少本项目要求的固定证书验签、清单模型、独立 updater 事务回滚、NSIS/卸载元数据、delta 与严格路径校验；可作为参考，不作为核心 |
| `reqwest`（工作区已有 0.12） | 复用 | 复用水池/超时/TLS/代理；需配置 native roots、系统代理、重定向白名单/最终主机校验；不新增更新环境变量 |
| `tokio`、`serde`、`serde_json`、`thiserror`、`tracing` | 复用工作区现有 | 已在 desktop/gateway 依赖中；更新任务复用 UI runtime，更新器本身不需要网络 runtime |
| `semver` | 新增 | 版本比较与预发布语义的标准实现，避免自制字符串比较 |
| `sha2`（+ `base64`/`hex`） | 复用/新增小依赖 | 清单、资产、delta 结果校验；工作区已有 `sha2` |
| RSA/证书解析（`rsa` + `x509-parser` 等，或 Windows CNG 绑定） | 建议评估后择一 | 同一证书公钥验签清单；需求很小；先做 spike/单测；避免引入完整 TLS/PKI 栈 |
| Authenticode 验签 | CI 用 `signtool`/WinVerifyTrust；运行时可用现有 `windows-sys` 可选验证 | 不把 WinVerifyTrust 作为更新唯一门禁（见 §3.4）；若选强制则补用户导入流程；无需在 UI 进程引入浏览器/WebView 依赖 |
| delta：CDC+zstd 自研 `chrdelta-v1`，或成熟 bsdiff crate | 先评估后定 | 首选纯 Rust、有界内存、可测；`zstd` 解压/压缩依赖需审核许可证/构建；HDiffPatch 的 C++ 工具链和许可证成本对首版不划算 |
| `ed25519-dalek`/`ring` | 备选，不作为首选 | 仅当决定独立更新密钥或把清单签名换成 Ed25519 时使用；同证书 RSA 方案可避免第二锚；`ring` 主要随 rustls/TLS 间接进入 |
| `zip`、`zstd`、`windows-sys` | 按实现需要 | payload 归档/解压、delta 压缩、Windows 替换/进程/注册表 API；需做路径逃逸和 zip bomb/大小上限防护 |

新增依赖都必须锁文件、许可证/漏洞审查（PRD §13.2）并限制 feature，避免把 HTTP/WebView 等大依赖带进更新器；更新器应尽量小。

---

## 6. 增量/差异更新

### 6.1 为什么不能只做“逐文件替换”

当前新桌面是**单 exe**。逐文件替换时，只要 `chiron-desktop.exe` 任一字节变化，就要下载整个新 exe；按 gzip/zstd 压缩后的全量下载与完整安装包相差不大，无法达到“减轻网络压力”的真实目标（PRD §4.2 还把增量升级包目标设为 ≤10MB）。因此增量必须细到**文件内部的二进制差异**，或者使用分块内容寻址；只做“哪些文件变了”的清单不够。

### 6.2 候选方案比较

| 方案 | 网络节省 | 复杂度/风险 | 结论 |
| --- | --- | --- | --- |
| 逐文件替换 + 每文件 zstd | 只省未变文件 | 最低；单 exe 场景基本等于全量 | 作为 full 回退的基础，不作为“增量”卖点 |
| 逐文件二进制 diff（bsdiff/HDiffPatch/qbsdiff/zstd patch-from） | 高；对代码/链接布局变化仍有效 | 需要 base 版本文件；bsdiff 内存/CPU/维护性需评估；HDiffPatch 引入 C++ 构建；patch 格式要固定版本并做防路径/防膨胀测试 | **推荐方向**；首选用可维护的纯 Rust 实现或小自研 CDC 差分 |
| CDC 分块 + 独立压缩块 + 清单 Range（旧 `files.json` 思路） | 高；天然支持多 base，资产与 base 无关 | 需要 HTTP Range、块偏移/解压、块哈希校验、多次请求；旧链已证明可行但代码复杂；单 exe 也要块级处理 | 适用于未来多文件/资源型桌面；首版新链不选为主路径 |
| NSIS 增量（blockmap/二进制 patch 安装包） | 不稳定；NSIS 固实压缩使小改动的压缩流大面积变化 | 依赖安装器格式/electron-builder 工具链；与自定义 NSIS 不匹配 | 不采用 |
| 只发全量 NSIS | 无增量收益 | 最低 | 仅首次安装/回退/`requires_installer` |

### 6.3 推荐的最小可行格式

**逐文件清单 + 每个 base 版本一个 delta bundle**：

- 稳定来源：GitHub Releases。每个发布都带**完整 payload**（全量更新用，也作为后续 delta 的 base 来源）和可选的 delta bundle；delta 永远不替代 full 的保留。
- 建议格式 `chrdelta-v1`：对每个变化文件，用同一套内容定义分块（CDC，如 FastCDC/Gear 滚动哈希）分别切旧文件和新文件；对旧块建立 hash→offset/len 索引；新文件中能在旧文件找到的块发 `COPY(base_offset, len)`，找不到的字节以 `INSERT` 段写入并用 zstd 压缩。文件头含格式 magic/version、`base_sha256`、`target_size`、`target_sha256`、操作数/最大大小等；bundle 含多个文件条目（路径用 `/` 分隔、禁止 `..`/绝对路径/反斜杠/保留名，路径上限并拒绝重复/大小写冲突）。客户端从本机安装树读出 base 文件（必须匹配 `base_sha256`），流式重建到 staging，边写边算 target hash；不允许指向 base 之外的拷贝越界，解压后总大小不得超过清单声明。若评估采用 bsdiff 类库，也同样包在带版本/哈希的 `chrdelta-v1` 容器里，manifest 的 `algorithm` 字段标识，便于未来替换。
- 为什么用 CDC 而不是对压缩后的安装包做 diff：NSIS/zip 的压缩流对位移敏感，字节级 diff 可能被放大；CDC 在未压缩文件内容上找重复块，对插入/删除/重排更稳，且不需要给每个 base 存整个旧文件到客户端（客户端本来就有旧安装文件）。代价是要维护小块索引和 patch 格式测试；这比引入 C++ 工具链更可控。
- bundle 按 base 版本生成：`base_version=2.270101.1 → target=2.270101.2` 一个资产（可含多个文件补丁；本例只有一个 exe）。只为**最近 K 个稳定发布**（建议 K=3）生成，控制 CI 产物数量与构建时间；用户从更老版本升级走 full。如果文件补丁总体积 ≥ 对应全量 payload 的约 90%，不发布该 base 的 delta，直接走 full，避免“补丁比全量还大”。
- 清单结构（payload 内的关键字段示意；整个 payload 被 §3.2 的信封签名保护）：

```json
{
  "schema": 1,
  "kind": "chiron.update.manifest",
  "app": "chiron-desktop",
  "channel": "stable",
  "version": "2.270101.2",
  "tag": "V2.270101.2",
  "published_at": "2027-01-02T00:00:00Z",
  "min_updater_version": "2.270101.1",
  "files": [
    { "path": "chiron-desktop.exe", "size": 12345678, "sha256": "…" },
    { "path": "chiron-updater.exe", "size": 2345678, "sha256": "…" }
  ],
  "full": {
    "asset": "chiron-desktop-2.270101.2-win-x64-payload.zip",
    "size": 4567890,
    "sha256": "…"
  },
  "deltas": [
    {
      "base_version": "2.270101.1",
      "base_tree_sha256": "…",
      "algorithm": "chrdelta-v1",
      "asset": "chiron-desktop-2.270101.2-win-x64-delta-from-2.270101.1.bin",
      "size": 1234567,
      "sha256": "…"
    }
  ],
  "installer": {
    "asset": "chiron-desktop-2.270101.2-win-x64-setup.exe",
    "size": 21000000,
    "sha256": "…"
  },
  "requires_installer": false,
  "notes": "本版本修复……"
}
```

`base_tree_sha256` 建议按排序后的 `path + NUL + size + NUL + sha256` 规范化计算，避免对 zip 容器字节敏感。`files` 是目标安装树的权威清单；`full` 必须能重建它；delta 仅代替“下载变化文件”这一步。

### 6.4 生成、选择与应用流程

- **生成（CI）**：
  1. 从 GitHub Releases 取最近 K 个稳定版本的**完整 payload**（不是 NSIS 安装包；自己发布的 payload 才是稳定格式），验证其清单签名/资产 hash，解压到临时 base 目录。保留至少 K 个版本的 full payload 资产（旧 Release 不要删除）；每个新 Release 都自带 full。
  2. 以目标安装树和每个 base 树做差异：新增/删除文件由清单表达，变化文件生成 `chrdelta-v1`；超过大小阈值/生成失败则省略对应 delta（客户端回退 full）。
  3. 生成 full payload（目标树全部文件，zip 或自定义归档；需固定文件顺序/路径校验）和 NSIS 安装包（同一目标树），计算大小/SHA-256；生成清单、签名；上传顺序为先 installer/payload/delta、最后 `chiron-update.json`；发布前跑离线重建验收。
  4. 保留策略：每版本同时保留 full payload + installer +（可选的）delta；至少最近 K 个版本的 full payload 作为未来 base。不要在发版后替换/重传同版本资产；若必须重发，必须发新版本号（清单/hash/升级单调性都可能受影响）。
- **客户端选择**：
  1. 验签清单 → 检查版本/频道/格式/updater 最低版本。
  2. 计算当前安装树基线（至少当前目标文件列表的 hash；最好重算当前文件的实际 hash），匹配清单的 `base_tree_sha256`/`base_version`；没有匹配的 delta → 选择 full。若 `min_updater_version` 高于当前更新器，不能直接用旧更新器应用：走 `requires_installer`/full NSIS 或提示先完成一次桥接更新；首版固定格式可避免此问题。
  3. 有匹配 delta 且 `delta.size < full.size`（或多文件场景只下载变化项）→ 先下载 delta；失败/不匹配/重建 hash 错则清理并下载 full（同一用户确认下透明回退，不额外要求用户再点一次）。始终有 full 兜底，网络费用最坏等于全量。
- **应用位置**：delta 的 patch 解码与重建在 `chiron-update` lib（主进程后台）的 staging 中做，不在 NSIS、不在更新器里；更新器只对**已经重建并验过 hash 的最终文件**做事务替换。这样下载失败/补丁失败不会碰安装目录，更新器保持离线简单。
- **完整性与回滚**：清单签名 + 资产 hash + 每个 base 的 hash + 重建后目标 hash；staging 全部通过才应用；应用失败用备份回滚（§5.4）。delta 解析器必须有严格长度/边界/路径校验和 fuzz/单测（防 zip bomb、整数溢出、越界 COPY、路径穿越）。

### 6.5 首版与旧版本边界

- `V2.270101.1` 是首个 Rust 生产版本：**没有更早的 Rust base**，因此首个 Release 只有 full payload/installer，清单 `deltas: []`；增量能力可以在代码里先实现并通过测试，但首个版本不会有可下载 delta。`V2.270101.2` 起从 `V2.270101.1` 生成首个真实 delta。若用户从 `V2.270101.1` 直接跳到 `V2.270101.5` 且超出 K，走 full。
- 旧 Electron 版本不能消费新清单，也不能作为新 delta 的 base；它们的 `latest.yml`/`files.json`/Ed25519 `.sig` 与新链无关。首个 Rust 版本必须手工安装（或做 §7.2 的一次性过渡）；不要为了“增量”去兼容旧 `files.json` 格式，旧数据的二进制差异也不是新安装树。
- 若未来引入多个二进制/资源文件，同一 manifest/updater 可自然扩展；`requires_installer=true` 留给安装布局/依赖变化（比如新增 WebView2/服务），不要用它处理普通的代码更新。
- 时点/容量目标：以现有单 exe 为目标，增量包应显著小于全量；PRD 的 ≤10MB 是待真机测量验证的目标，不是本报告能保证的事实。CI 应在每次发布报告 full/delta 的大小与选中比例，若长期没有收益就回退为只保留 full（功能上不阻断）。

---

## 7. CI/CD 与发布流程

### 7.1 新 workflow 设计（建议 `.github/workflows/desktop-rust-release.yml`）

| 阶段 | Runner | 内容 |
| --- | --- | --- |
| `build` | `windows-latest`（x64） | checkout（`fetch-depth: 0` 供发布说明/构建提交）；固定 Rust 1.100.1（与 `rust.yml` 一致）和缓存；安装固定版本 NSIS；读取 `cargo metadata`/workspace 版本，断言 tag 与版本一致、映射合法；`cargo build --release --locked -p chiron-desktop -p chiron-update`（同时产出 `chiron-updater`）；运行 `chiron-update` 单测（不联网）；签名 `chiron-desktop.exe`/`chiron-updater.exe`；收集安装树；生成并签名 NSIS setup；组装 full payload；下载最近 K 个稳定 Release 的 payload（需要 GitHub 读权限）生成 delta；生成并签名清单；生成 SHA-256 清单/人工可读发布说明；上传 workflow artifact（或直接创建草稿 Release，见下） |
| `release-draft` | `windows-latest` 或 `ubuntu-latest` | 用 `GITHUB_TOKEN`（`contents: write`，仅此 job）创建**草稿** Release（`draft: true`, `prerelease` 按频道）并上传资产；上传顺序：installer/payload/delta 先，`chiron-update.json` 最后；不先公开。使用 `gh release create --draft` 或受 pin 的 action；避免 `softprops/action-gh-release` 在多个 job 重复建 Release |
| `verify-uploaded` | 全新 `windows-latest` | 从草稿/已上传资产下载（或核对 API 返回的 size/digest），验证签名（导入公开证书或仅用固定证书指纹/离线验签工具）、清单签名、hash；用上一版本 payload 在临时目录重建并断言 hash；检查安装树与安装器可安装（可做静默安装到临时目录的冒烟）；失败则 workflow 红、Release 保持草稿 |
| `publish`（可选，人工） | `ubuntu-latest`，Environment `release` 人工审批 | 由有权限的人在确认签名、hash、变更说明后执行 `gh release edit <tag> --draft=false`（或 workflow_dispatch 审批 job 执行）；把 `prerelease` 标志与清单 `channel` 核对；公开后再跑一次下载校验（最好在另一台机器） |

- 触发：`on.push.tags` 使用 `V[2-9]*`（首版直接从 `V2.270101.1` 开始；如只写 `V2*`，未来大版本要改 workflow）或 `V*` 但确保旧 workflow 不再响应新 tag；`workflow_dispatch` **默认只构建/上传 artifact，不创建公开 Release**，可带显式输入（如 `create_draft: true`）用于演练，且不修改仓库文件。只接受从 `main` 上可到达的 commit 的 tag（workflow 检查 `git merge-base --is-ancestor` 或要求分支保护下创建）。
- 版本校验：tag 名 = `V` + workspace 版本；推 `V2.270101.1` 必须对应 `Cargo.toml` 的 `2.270101.1`；tag 不匹配立即失败，不发布半成品。不要把 tag 当唯一真相去改写 Cargo/package 文件。
- 权限/供应链：`permissions: contents: read` 顶层，`release` job 才 `contents: write`；actions 尽量 pin 到 commit SHA；构建资产签名 job 使用 Environment secret 并只读源码；不要从 PR 触发的 job 取私钥；`release` Environment 加 required reviewers；标签保护只允许维护者创建 `V*`；Cargo 使用 `--locked`；记录 `rustc --version`/commit/NSIS 版本到构建元数据/清单可选字段。
- 发布资产（草稿）：`chiron-desktop-<version>-win-x64-setup.exe`、`chiron-desktop-<version>-win-x64-payload.zip`、`chiron-desktop-<version>-win-x64-delta-from-<base>.bin`（0..K 个）、`chiron-update.json`；可选 `SHA256SUMS`（人工核对，不替代清单）。不要上传 `latest.yml`、`files.json`、`blockmap`、`builder-debug.yml` 等旧链资产（除非 §7.2 的一次性迁移方案）。
- 首次发布 `V2.270101.1` 的清单不能有 delta（无 base），但发布 job 要能处理“没有上一个稳定 Release”的分支；`V2.270101.2` 开始验证 delta 生成。
- 当前无法自动验证的部分：真实 GitHub CDN/限流/发布页跳转、不同网络/企业代理、SmartScreen/UAC 的实际显示、Windows 10/11 干净机与非管理员账户、杀软误报、真实安装/卸载/重启/升级、文件占用和断电、从旧 Electron 迁移、自签证书导入体验、GitHub 发布后“latest”可见性；这些需要真机/人工验收（§8）。

### 7.2 旧发布流程何时停用、如何避免双发

- 先决条件：新 workflow 的 `workflow_dispatch` 演练（无 tag、无公开 Release）通过；在临时/测试仓库或非公开发布 tag 上验证草稿→公开、签名、hash、delta 和 §8 的本地/VM 验收；确认新安装器能处理旧 Electron 迁移。**验证完成前不要打 `V2.270101.1` 正式 tag，也不要合入触发旧链的改动**。
- 切到 `main` 时一次完成：将 [desktop.yml](../.github/workflows/desktop.yml) 的 tag 触发从 `['v*', 'V*']` 收窄为旧版本范围（例如 `['V0*', 'v0*', 'V1*', 'v1*']`，如果还要维护旧版）或删除该 workflow；新 workflow 触发 `V2*`/`V[2-9]*`；同一 PR 中 bump `rust/Cargo.toml` 到 `2.270101.1`、刷新 `Cargo.lock`、更新 PRD/overhand 的过时“未拍板/未接线”描述（如需要），并在 `main` 上创建 tag。不要在旧 `desktop.yml` 仍响应 `V2*` 时 push tag：两个 workflow 都会处理同一 tag，可能各自建/追加 Release、互相覆盖或串用草稿，旧链还会产 `latest.yml`。
- 无论旧 workflow 是否保留给旧版本维护，旧 `scripts/publish_release.py` 不应在新 Release 上使用（它假定有 `latest.yml` 和 `.sig`）；新发布人工步骤是核对草稿后 `gh release edit ... --draft=false`。旧 `publish_release.py` 的草稿门禁思路保留，脚本按新资产更新（实现任务），不要直接运行旧的。
- `rust.yml` 保留为 PR 门禁；新 crate 加入 workspace 后会自动被 fmt/clippy/test/rustdoc/wasm 检查。旧 `ci.yml`/Go/Python/Vue 门禁在 B2–B6 退役门禁满足前仍按 PRD §13 保留，不能因新发布链先“变绿”而删除。

### 7.3 Secrets 与仓库配置清单

| 名称 | 用途 | 说明 |
| --- | --- | --- |
| `CHIRON_RELEASE_PFX_BASE64`（建议名） | GitHub Environment `release` Secret：生产自签证书 PFX 的 base64 | 仅在签名 job 读取；不要与旧 `WIN_CSC_LINK` 混用，除非决定共用证书并统一迁移 |
| `CHIRON_RELEASE_PFX_PASSWORD`（建议名） | 上述 PFX 的密码 | 仅在签名 job 使用；不写入命令行/日志/产物 |
| `GITHUB_TOKEN` | 自动提供 | 发布 job 需要 `contents: write`；无需额外 PAT |
| （可选，仅旧链/过渡）`CHIRON_UPDATE_SIGNING_KEY` | 旧 Electron Ed25519 更新签名私钥 | 新链默认不用；只有做一次性旧客户端自动升级过渡时才保留，并须审批 |
| `release` Environment | required reviewers/protected branches | 限制谁可签名/公开发布；建议仅 `main` 上的 tag |

仓库侧还需要：分支保护（`main` 必须线性/PR）、tag 保护（只维护者可创建 `V*`）、`GITHUB_TOKEN` 默认只读、允许的 actions 策略、私有密钥/证书 `.gitignore` 与 gitleaks 规则；不要把证书密码或 PFX 放到仓库变量/PR 可读的 Actions 配置里。

### 7.4 本地可验证步骤（不依赖真实 GitHub 网络也可以做）

（实现后可按以下顺序验收；本次未执行）

1. 单元测试：`cargo test -p chiron-update`（或新 crate 名）——版本映射、semver 比较、清单校验、验签（测试证书与固定锚注入）、delta、hash/大小不符、路径逃逸、配置校验、回滚/计划/状态机；全部离线。
2. 本地桩服务：用测试构建注入本地 HTTP 源（不能通过生产环境变量/配置覆盖 URL；用依赖注入或仅测试 feature）。在 `127.0.0.1` 提供清单/资产，覆盖新版本、同版本、旧版本、预发布/错误频道、404/429/超时/截断/签名错误/hash 错误/磁盘不足模拟；验证启动检查静默、手动检查报错、用户确认、下载/校验/staging、delta 失败回退 full、崩溃恢复和回滚。
3. 签名本地验证：用测试/生产证书在本地签一个 exe，导入公开证书后运行 `signtool verify /pa /v`（或用现有 [sign-windows.ps1](../scripts/sign-windows.ps1) 改造成新路径），并额外核对签名证书 SHA-256 等于固定锚；验证未签名/改一字节/缺时间戳被拒。清单签名/验签用新工具往返。
4. 安装器本地验证：`cargo build --release -p chiron-desktop -p chiron-update` 后生成安装树，`makensis` 构建 setup；在干净 Windows VM（非管理员账户）检查安装目录、快捷方式、HKCU 卸载项、无服务/无管理员、启动、退出、卸载；再测静默安装/卸载参数和带旧 Electron 安装时的迁移提示。
5. 升级/回滚真机验证：在 VM 中先装旧版 full，再用本地/测试 Release 目录（或真实预发布 Release）走更新提示 → 确认 → 下载 → 校验 → staging → 更新器退出/替换 → 新版本启动确认；模拟新版本启动失败、文件占用、断电/杀进程，确认回滚与结果提示；卸载后确认数据保留/可选清理。
6. 真实 GitHub 验证：使用非公开/预发布 tag（或专门测试仓库）走一次真实 workflow 草稿→人工校验→公开→客户端检查，覆盖 GitHub 重定向/CDN/限流；之后再打正式 `V2.270101.1`。只有维护者手动操作的部分（创建 tag、Environment 审批、公开）不要交给 PR 自动流程。

### 7.5 发版前门禁（建议）

- [ ] `main` 上对应 commit 的 `rust.yml` 全绿；`chiron-update` 新测试、clippy、doc、wasm 检查通过；`cargo build --locked --release` 产物来自 `Cargo.lock` 一致构建。
- [ ] tag/版本/安装包版本/资源版本/清单一致；无未签名 exe/安装器。
- [ ] 每个 PE 通过 `signtool verify /pa` 且包含时间戳、签名证书 SHA-256 == 仓库锚；清单签名验证通过；资产 size+SHA-256 与上传后下载复算一致。
- [ ] 本地/CI 的 N-1→N 更新、delta、full 回退、回滚、安装/卸载验收通过；测试证书没有被当作生产锚。
- [ ] 草稿 Release 资产列表无旧链 `latest.yml`/`files.json`/`.sig` 混入；旧 workflow 不再响应本 tag；PRD/overhand 的未完成表述在发布说明中如实反映。
- [ ] 真机清单（干净 Win10/11、非管理员、无网络/代理/杀软、全量/增量/回滚/旧版迁移）有记录；否则不宣称“生产验收完成”。

---

## 8. 实现顺序、文件清单与验收测试

### 8.1 可独立验收切片

| 切片 | 内容（建议路径） | 独立验收 |
| --- | --- | --- |
| **P0 发布身份与配置** | 版本 bump 与 `Cargo.lock`（实现时，不在本次）；`rust/crates/chiron-desktop/build.rs` + 共享版本映射；`rust/crates/chiron-update/` 的 `trust.rs`、`trust/chiron-release-codesign.cer`、`model.rs`（配置结构/清单结构）、`config.rs` 解析与默认；`chiron-desktop/src/config.rs` 增加 `updates` 段（并可改默认数据根）；Settings 只读“关于”区块 | 版本映射单测；固定锚单测；配置缺省/非法值/原子保存测试；不联网；证书/Secret 由用户提供 |
| **P1 清单/验签/网络核心** | `chiron-update`：`verify.rs`（清单信封验签）、`version.rs`、`source.rs`（GitHub URL/重定向白名单/超时重试/beta 预留）、`download.rs`（`.part`+hash）、`state.rs`；测试桩 | 本地 HTTP 桩覆盖新/旧/同版本、频道、404/429/5xx、超时、签名/哈希篡改、截断、重定向逃逸、无网络；`cargo test -p chiron-update` 全离线 |
| **P2 安装器与签名流水线** | `deploy/windows/installer.nsi`；`scripts/sign-release.ps1`（或改造 `sign-windows.ps1`）；`scripts/make-update-manifest`（Rust xtask 或脚本）；`desktop-rust-release.yml` 草稿构建；新默认数据根与旧数据隔离 | Windows runner 产出可安装 setup；`signtool`/清单验签通过；干净 VM 非管理员安装/卸载/数据保留；workflow_dispatch 只上传 artifact，不公开 Release |
| **P3 更新器与 full 路径** | `chiron-update/src/plan.rs`、`backup.rs`/`apply`、`bin/chiron-updater.rs`（锁、等待退出、备份、替换、回滚、result/健康标记）；`chiron-desktop/src/update.rs`（启动检查、UI 状态、确认、调用 updater）；Settings 更新入口 | 本地 stub + VM：full payload N→N+1、拒绝降级、签名/hash 错拒绝、退出/重启、失败回滚、锁/并发、离线静默、日志脱敏；更新器无网络访问 |
| **P4 delta** | `chiron-update/src/delta.rs`、`staging.rs`；CI 拉取旧 payload/生成 delta；清单 `deltas`；大小阈值/回退 | N-1→N 选 delta 并重建 hash；base 不符/资产坏→完整回退且安装目录未改；补丁大于 full 时省略；单测/fuzz/路径与膨胀防护 |
| **P5 切换与真机验收** | 旧 `desktop.yml` 收窄/停用、`main` 合并、tag `V2.270101.1`（首版 full）、`V2.270101.2` 首个 delta；发布说明/迁移指引；旧 Electron 迁移策略（见 §7.2/未决项） | 真实 GitHub Release 草稿→公开→客户端检查更新；干净机安装/更新/卸载/回滚；旧 Electron 用户迁移；PRD/overhand 更新与证据入库 |

依赖顺序：P0/P1 可并行；P2 依赖 P0 的版本/证书/签名脚本；P3 依赖 P1、P2；P4 依赖 P3（共用 plan/应用器）；P5 最后。首个 `V2.270101.1` 在 P3 完成、P4 代码就绪后即可发布（无 delta 资产），不要为了等 delta 而推迟首次版本；`V2.270101.2` 是首个必须验证 delta 的发布。

### 8.2 文件/模块清单（建议，全部待实现）

- 新增 crate `rust/crates/chiron-update/`（加入 workspace members）：`Cargo.toml`；`src/lib.rs`；`src/trust.rs`；`src/trust/chiron-release-codesign.cer`；`src/model.rs`（清单/信封/资产/配置 schema）；`src/version.rs`；`src/verify.rs`；`src/source.rs`；`src/download.rs`；`src/delta.rs`；`src/staging.rs`；`src/plan.rs`；`src/config.rs`；`src/state.rs`；`src/bin/chiron-updater.rs`；`tests/`（本地 HTTP/文件系统/签名 fixture）；可选的 `build.rs`/共享版本映射模块。
- 修改（实现阶段，不在本次）：`rust/Cargo.toml`（members、version）；`rust/crates/chiron-desktop/Cargo.toml`（依赖 `chiron-update`、`sha2` 等）；`rust/crates/chiron-desktop/build.rs`（版本资源）；`src/main.rs`（启动检查/结果消费/更新器退出流程）；`src/config.rs`（`updates` 默认/校验/保存、数据根决策）；新 `src/update.rs`；`rust/crates/chiron-ui/src/pages/settings.rs` 与 `shell/` 相关（更新/关于 UI、确认对话框、进度/错误）；`rust/crates/chiron-updater` 若选择独立 crate 而非 bin，需同步 workspace；`rust/crates/chiron-platform` 如复用单实例锁/Windows API。
- 新增发布资产/脚本：`deploy/windows/installer.nsi`（或分文件 include）、`deploy/windows/version.h`/生成逻辑、`scripts/sign-release.ps1`、`scripts/generate-update-manifest.*`、`scripts/verify-update-release.*`（可基于现有 `sign-windows.ps1` 改造，路径可本地可测）、`.github/workflows/desktop-rust-release.yml`、`.github/workflows/rust.yml` 中新增测试自动覆盖（workspace）或显式 job；发布说明模板/迁移说明。
- 现有可复用但需适配：`scripts/sign-windows.ps1`（验签/时间戳判定逻辑可复用；默认目录、Secret 名、无证书跳过策略需改）；`scripts/new-codesign-cert.ps1`（仅参考生成逻辑，不要直接导出到仓库默认目录）；`frontend-vue/electron/*` 与 `cmd/chiron-updater` 只作为设计参考，不能被 Rust 新发布链运行时依赖；旧 `desktop.yml` 在切换 PR 中处理；`publish_release.py` 不在新链继续使用（可重写为新资产校验脚本）。
- 不新增 `CHIRON_UPDATE_*` 环境变量；`CHIRON_CONFIG_PATH`/`CHIRON_DATA_DIR` 保持为既有 bootstrap。

### 8.3 验收测试矩阵（必做）

| 类别 | 场景 | 期望 |
| --- | --- | --- |
| 版本 | 候选大于/等于/小于当前；含预发布；非法 semver；tag/版本不一致；Windows 映射边界 | 仅大于当前且字段匹配时 `Available`；相等/更小/非法拒绝；release job 拒绝不匹配 tag |
| 离线/启动 | 无网络、DNS 失败、5s/30s 超时、启动慢网 | 窗口正常显示；启动检查静默结束；不弹模态错误；手动检查有可行动提示 |
| 频道 | stable 收到 beta 清单；beta 预留；prerelease 标记 | stable 拒绝 beta；stable 不选 prerelease；无降级 |
| 网络 | 404/403/429/5xx；`Retry-After`；截断；重定向到非白名单域；超大响应 | 按策略重试/失败；不执行；最终主机不符拒绝；不泄露 token/签名 query |
| 清单 | 缺字段/重复字段/未知 schema/过大/路径非法/资产名带路径/重复键 | 验签后严格拒绝，不部分接受 |
| 签名 | 正确签名；改一字节 payload；错误证书；用旧/轮换外锚；无签名；算法降级（MD5/SHA-1） | 仅固定锚且格式/算法白名单通过；其余拒绝；生产构建无环境/配置覆盖入口 |
| 资产 | size/哈希不符；`.part` 未完成；多下载并发；重复点击；重试重复计数 | 校验失败删除并拒绝；无法绕过；同一时刻只有一个任务 |
| Delta | 正常 base；错误 base/篡改 base；缺 delta/算法未知；资产坏；重建 hash 错；补丁抛错/截断/解压膨胀/路径穿越；delta 比 full 大 | 正确 base 重建成功且 hash 一致；任何失败不碰安装目录并回退 full；大补丁被省略/回退；解析器拒绝恶意输入 |
| 应用 | 备份失败；替换失败；删除失败；回滚失败；文件被占用；断电/强杀；陈旧锁；两个更新器 | 应用失败恢复到旧状态；回滚失败不启动任何版本并保留备份；陈旧锁不误杀活进程；并发互斥；下次启动识别未完成事务 |
| 重启/健康 | 新版本成功写就绪标记；启动即崩溃；启动超时；UI 未就绪；DB 迁移失败 | 成功清理备份；失败回滚旧版本并重启；不循环自动重试同一失败版本；迁移边界按策略处理 |
| 升级/卸载 | N→N+1（full）、N→N+1（delta）、跨 K 版本、旧版目录/数据、卸载保留数据、可选清理、快捷方式 | 版本正确、文件 hash 正确、数据保留；未知用户文件不删；卸载干净但默认保留用户数据；旧 Electron 数据不动 |
| 安全/日志 | 日志中不应出现路径敏感信息/完整签名 URL/密钥；更新器无网络调用 | 日志脱敏；更新器离线可用（用网络命名空间/桩确认无请求） |
| UI | 更新提示非模态；下载/安装确认；取消；稍后；手动检查；离线错误；成功/回滚提示 | 不阻塞启动/不自动下载/不自动安装；文案可操作；状态不重复弹窗 |
| 安装器 | 非管理员、无服务/无管理员提权、干净 Win10/11、系统代理、不同 DPI/语言、旧 Electron 安装检测 | 安装成功、不创建服务、不写 HKLM、旧版迁移按策略 |

### 8.4 需要用户实际操作/授权的事项

1. **生成并保管生产自签证书**：在离线/受信机器上生成 RSA 代码签名证书，确定 Subject/年限；把 PFX + 密码放入密码管理器/受控位置，把只有公开 `.cer` 和指纹交给实现；不要把生产私钥交给自动化 agent/不可信 CI。
2. **配置 GitHub Secrets/Environment**：创建 `release` Environment（required reviewers），填入新 PFX/密码 Secret；确认谁能打 tag/批准发布；决定是否保留旧链 Secret（如要做过渡）。
3. **决定并授权旧链切换**：何时把 `desktop.yml` 的 tag 触发收窄/停用、何时创建 `V2.270101.1` tag、是否做一次性旧客户端自动迁移（§7.2）、合并到 `main` 的审批。
4. **确认新数据根策略**：是否把 Rust 版用户数据改为 `%APPDATA%\Chiron\v2` 等新目录（推荐），以及卸载时是否提供“删除新版用户数据”选项（默认否）；确认旧 Electron 数据永久保留/不迁移。
5. **确认证书信任体验**：接受“不要求用户导入根证书、SmartScreen 首次仍警告”的推荐路径，或决定强制 WinVerifyTrust（则用户必须导入、更新流程会多一步）；确定是否将来购买 OV/EV 证书。
6. **真机验收授权/执行**：需要一台干净 Windows 10/11 x64（非管理员）做安装、启动、升级、卸载、无网络、杀软、回滚、旧 Electron 共存/迁移验收；这些不是 CI 单测能替代的。
7. **真实验证资源**：允许创建非公开/预发布 GitHub Release 用于端到端检查；若需要旧客户端过渡，需授权在首个版本资产中保留旧 `latest.yml`/`.sig` 兼容资产并保留旧签名 Secret。

---

## 9. 风险与未决问题

| 风险/未决项 | 影响 | 当前建议 |
| --- | --- | --- |
| 自签名无法消除 SmartScreen/杀软警告；首批用户需“仍要运行” | 首装转化率/企业环境受阻 | 发布说明明确步骤；可选导入证书；未来评估 OV/EV；不要把导入证书宣传成消警告 |
| 同证书签清单与 Authenticode 的合规/密钥用途 | 若组织政策禁止一钥多用，需第二把密钥 | 先确认政策；备选独立 Ed25519/CMS 密钥，但需固定两锚并更新配置模型（仍不可运行时配置） |
| 运行时验签不走 WinVerifyTrust 是否满足“只信任该证书” | 审计口径/用户预期 | 信任来自编译期证书指纹 + 清单签名 + hash；Authenticode 在 CI 强制；若审计要求必须 OS 链验证，则改为强制导入流程 |
| 版本映射 `2.27.101.1` 与展示 `2.270101.1` 不同 | 支持/排障困惑 | 文档和 About 同时显示“semver/DisplayVersion”和 Windows 数值版本，提供解释；构建期测试 |
| 增量算法自研/依赖选型 | 补丁兼容性、性能、内存、后续维护 | 先用有界内存的 CDC+zstd 小实现并做 fuzz/性能测试；若成熟 bsdiff 库更优，用 `chrdelta-v1` 容器/`algorithm` 字段替换；每版实测 full/delta 大小 |
| K 个 base 的策略与 GitHub 资产保留 | 旧版本用户可能只能 full；删旧 Release 会导致无法生成 delta/无法手动回退 | 至少保留最近 K 个稳定版本全部资产且不重写同版本资产；删除 Release 作为单独审批动作 |
| 单 exe 更新/备份峰值磁盘与占用 | 磁盘不足/杀软导致失败 | 预检空间、写 staging、备份后替换、重试、回滚；失败保留旧版本可用 |
| DB schema 变化后的自动回滚 | 旧二进制打不开新库 | 首版无迁移；之后提升 schema 的版本先做 DB 快照或声明不支持 post-start 回滚；不能虚假承诺 |
| 新旧 Electron 共存/迁移与数据根碰撞 | 旧配置被覆盖、旧卸载器误删新文件、用户困惑 | 新安装目录 + 新数据根（建议）+ 安装器先卸载旧版；旧数据不动；旧客户端自动升级（latest.yml 过渡）是否值得另定 |
| 旧 Electron 客户端收不到新版本更新通知 | 旧用户停留在旧版 | 发布说明引导手动下载；如业务要求，做一次性 `latest.yml`+旧 Ed25519 `.sig` 过渡（需保留旧私钥）；否则接受手动迁移 |
| `desktop.yml` 与新 workflow 双发 | 一个 tag 两个 Release/旧资产混入，客户端看到错误清单 | 切换 PR 同时收窄/停用旧 tag 触发；新 workflow 只接新 tag；发版门禁检查资产列表 |
| GitHub API 限流/网络/代理 | beta 检查不稳定；企业网可能无法访问 | stable 用 `/releases/latest/download` 避开 API；不做 token；提供手动下载；实现时实测系统代理/原生 TLS |
| GitHub Release 资产大小/数量限制 | 未来 payload 增长或资产过多 | 单资产保持 <2 GiB（首版目标远低于）；每版本资产数量少；避免把 blockmap/调试文件上传；以 GitHub 当前文档为准 |
| 证书轮换/丢失窗口期 | 不能自动升级，用户需手动重装 | 双锚桥接发布；离线备份；protected environment；应急手册；自签无 CRL，泄露时不能只靠自动更新补救 |
| 本报告建议的代码/配置尚未实现，且 PRD/overhand 仍写未完成 | 被误读为已交付或“10× 目标已达成” | 实现前保持“未落地”；本次只新增设计报告；按 §8 切片验收后再更新 PRD/overhand/发布说明；不宣称性能/体积目标已达成 |

**待用户/lead 拍板的最小问题集**：

1. 新 Rust 版用户数据根是否采用新目录（推荐 `%APPDATA%\Chiron\v2`），还是保留 `%APPDATA%\Chiron` 并接受与旧 Electron 共用 `config.json` 的风险？
2. 是否接受“运行时只做固定证书验签、不强制 WinVerifyTrust”，从而用户不必导入根证书（首次 SmartScreen 警告仍存在）？
3. 同证书签清单+Authenticode 是否满足组织密钥用途政策？若不满足，选择独立 Ed25519 清单密钥（多一锚）还是用同证书 CMS？
4. 旧 Electron 用户是否必须自动升级？若必须，首个 V2 版本是否要额外发布旧链所需的 `latest.yml` + Ed25519 `.sig`（并保留旧签名 Secret）？否则按手工卸载旧版/安装新版执行。
5. 证书有效期取 3 年还是 5 年、谁保管离线 PFX、谁有权限批准 `release` Environment 和创建 tag？

---

## 附录 A：已核对的关键证据位置

- 版本/桌面入口：[rust/Cargo.toml](../rust/Cargo.toml)、[chiron-desktop/Cargo.toml](../rust/crates/chiron-desktop/Cargo.toml)、[main.rs](../rust/crates/chiron-desktop/src/main.rs)、[config.rs](../rust/crates/chiron-desktop/src/config.rs)、[runtime.rs](../rust/crates/chiron-desktop/src/runtime.rs)、[ui_runtime.rs](../rust/crates/chiron-desktop/src/ui_runtime.rs)、[single_instance.rs](../rust/crates/chiron-platform/src/single_instance.rs)、[migrations.rs](../rust/crates/chiron-store/src/migrations.rs)。
- 当前 CI/发布：[rust.yml](../.github/workflows/rust.yml)（仅检查）、[desktop.yml](../.github/workflows/desktop.yml)（旧 Electron 打包、草稿 Release、只上传 exe+latest.yml、未调用 sign-update/build-file-manifest）、[ci.yml](../.github/workflows/ci.yml)（旧栈门禁/构建 Go updater 等）。
- 旧签名/证书脚本：[sign-windows.ps1](../scripts/sign-windows.ps1)、[new-codesign-cert.ps1](../scripts/new-codesign-cert.ps1)、[generate-update-key.mjs](../scripts/generate-update-key.mjs)、[sign-update.mjs](../scripts/sign-update.mjs)。
- 旧增量/更新器参考：[update-pubkey.cjs](../frontend-vue/electron/update-pubkey.cjs)、[update-manifest.cjs](../frontend-vue/electron/update-manifest.cjs)、[update-incremental.cjs](../frontend-vue/electron/update-incremental.cjs)、[update-patch.cjs](../frontend-vue/electron/update-patch.cjs)、[update-check.cjs](../frontend-vue/electron/update-check.cjs)、[main.cjs](../frontend-vue/electron/main.cjs)、[electron-builder.yml](../frontend-vue/electron-builder.yml)、[build-file-manifest.mjs](../scripts/build-file-manifest.mjs)、[cmd/chiron-updater/main.go](../cmd/chiron-updater/main.go)、[publish_release.py](../scripts/publish_release.py)。
- 既有约束/现状文档：[prd-gpui-kit-rewrite.md](../docs/prd-gpui-kit-rewrite.md)（§4.2 包体/增量目标、§7.7 桌面集成未落地、§13 测试/CI/发布门禁与当前未接线项、§15 D-3 旧未决表述）、[overhand.md](../docs/overhand.md)（旧栈仍在、桌面/自动更新/安装器未验收）、[legacy-retirement-readiness.md](legacy-retirement-readiness.md)（Rust 无更新器/安装器，旧发布链仍是唯一 Windows 交付链）。

## 附录 B：建议的最小阶段产物清单

- 第一个可交付：`V2.270101.1` 的 NSIS 每用户安装器 + 签名的 `chiron-update.json`（`deltas: []`）+ full payload + `chiron-updater.exe`；本期完成 P0–P3，用户可手动安装/卸载/从设置页检查到更新（若已有可更新的后续版本）。不要在没有签名清单/固定证书的情况下把更新入口打开。
- 第二个可交付：`V2.270101.2` 的 `chiron-desktop-2.270101.2-win-x64-delta-from-2.270101.1.bin` 与 manifest `deltas`；本地/VM 验证 delta 重建、回退 full、失败回滚。之后再考虑 beta 频道、CDC 分块 Range、更多旧版 base 或企业 MSI，不要把这些拖进首个可用切片。
