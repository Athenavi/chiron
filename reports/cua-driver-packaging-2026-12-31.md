# cua-driver 0.73.7 内置资产打包调研报告

- 日期：2026-12-31
- 分支：`gpui-kit`
- 工作区：`D:\desket\compare\chiron`
- 范围：仅新增 `resources/cua-driver/**`、`scripts/fetch-cua-driver.ps1`、
  `scripts/verify-cua-driver.ps1` 和本报告
- 结论：**官方来源存在且已取得真实 Windows x64 构建**。已落盘二进制、原始归档、
  发布证据、许可证和 SHA-256 清单；`verify` 脚本实测通过，`fetch` 脚本可重复
  运行，篡改测试按预期失败。未修改 Rust/Cargo、installer/workflow、docs 或
  版本号，未执行 `git commit`。

## 1. 官方来源

### GitHub Release（采用）

- 仓库：<https://github.com/trycua/cua>
- Release：<https://github.com/trycua/cua/releases/tag/cua-driver-rs-v0.73.7>
- Release 标题：`cua-driver-rs: v0.73.7`
- 发布时间：`2026-12-08T12:17:09Z`
- Release manifest 中的 commit：`fb3fb6b9a05ac64c9a3775e226814aab2718a0c9`
- 采用资产：`cua-driver-rs-0.73.7-windows-x86_64-binary.zip`
- 资产
  URL：<https://github.com/trycua/cua/releases/download/cua-driver-rs-v0.73.7/cua-driver-rs-0.73.7-windows-x86_64-binary.zip>
- 资产大小：`33,202,254` 字节
- 资产 SHA-256：`6c631eabe1504c613d16567a2df245c441a7f37f11ca7818416e5085f9b2d8c3`

该 SHA-256 同时匹配 Release 提供的以下三个独立位置，而不是只依赖一次下载：

1. 下载得到的归档自身；
2. `SHA256SUMS` 中 `cua-driver-rs-0.73.7-windows-x86_64-binary.zip` 一行；
3. `release-manifest.json` 的 `assets` 条目（`bytes=33202254`，`sha256` 同上）。

归档内包含且仅包含 6 个文件：`cua-driver.exe`、`cua-driver-uia.exe`、
`cua-cursor-theme.exe`、`cua_driver_sdk.dll`、`cua_driver_node_runtime.node`、
`cua_driver_abi.h`。6 个文件全部原样放入 `resources/cua-driver/win32-x64/`，
没有重新编译、改名或修改。

Release 同时提供 Sigstore bundle。保留的归档 bundle 中，公开证书（Fulcio）
的 SAN 为
`https://github.com/trycua/cua/.github/workflows/cd-rust-cua-driver.yml@refs/tags/cua-driver-rs-v0.73.7`，
OIDC issuer 为 `https://token.actions.githubusercontent.com`，内嵌 commit 为
`fb3fb6b9a05ac64c9a3775e226814aab2718a0c9`、ref 为
`refs/tags/cua-driver-rs-v0.73.7`，Rekor `logIndex=4298796003`。**本次没有
独立完成 Sigstore 密码学验签**（原因见第 5 节）；bundle、`SHA256SUMS` 及其
bundle 作为证据原样保留。

### npm（官方包已核查，但不是 exe 来源）

- 包：`@trycua/cua-driver@0.73.7`，registry 元数据：
  <https://registry.npmjs.org/@trycua/cua-driver/0.73.7>
- 许可证字段：`MIT`
- 主包 tarball：
  <https://registry.npmjs.org/@trycua/cua-driver/-/cua-driver-0.73.7.tgz>
    - 大小：`100,809` 字节
    - 下载后计算的 SHA-256：`e8feaa8807a6efb75817cdd3da60fdc66158cbfdefae0001afd4c05d42a500a1`
- 官方 native 子包：`@trycua/cua-driver-win32-x64-msvc@0.73.7`
    - registry 元数据：<https://registry.npmjs.org/@trycua/cua-driver-win32-x64-msvc/0.73.7>
    - tarball：
      <https://registry.npmjs.org/@trycua/cua-driver-win32-x64-msvc/-/cua-driver-win32-x64-msvc-0.73.7.tgz>
    - 大小：`10,594,854` 字节
    - 下载后计算的 SHA-256：`ccac3b66d908819561e480169c39809fdabae8a923af187152cf8e6aabd827ef`
    - 许可证字段：`MIT AND MPL-2.0`
    - 内容：`cua_driver_sdk.dll`、`cua_driver_node_runtime.node`、
      `node-runtime-NOTICE.md`、`package.json`

关键发现：npm 包的官方 README 明确写明
“It does not bundle the `cua-driver` executable: ship that executable outside ASAR ...”。
主包只含 SDK 的 JS/TS 和绑定；win32-x64 原生子包也不含任何 `.exe`。因此 npm
不能提供产品所需的 `cua-driver.exe`；exe 只能取 GitHub Release 的二进制归档。
npm 原生子包用于核对文件列表，并提供原始 `node-runtime-NOTICE.md`（与 Release
tag 中的同名文件哈希一致）。

### PyPI（官方包存在，未采用为二进制来源）

- `cua-driver==0.73.7` 元数据：<https://pypi.org/pypi/cua-driver/0.73.7/json>
- 许可证字段：`MIT`
- 官方 `cua_driver-0.73.7-py3-none-win_amd64.whl`：
    - 大小：`30,931,877` 字节
    - 元数据 SHA-256：`7b988ced39e488ff86b677b7cca123249a380db5dd438925f4565dad686ed574`
    - URL：
      <https://files.pythonhosted.org/packages/83/12/0f00fdd5c060241224336af8ef4f3903c3fe1a5f4c8964ed8864eaa6d376/cua_driver-0.73.7-py3-none-win_amd64.whl>
- 调研时 PyPI 最新版本为 `0.87.0`。本次没有下载该 wheel，也没有用 wheel 再分发；
  它是版本/许可证的旁证，不替代 GitHub Release 的签名归档。

## 2. 落盘文件与哈希

### 运行文件（`resources/cua-driver/` 相对路径）

| 相对路径                                     |        字节数 | SHA-256                                                            |
|------------------------------------------|-----------:|--------------------------------------------------------------------|
| `win32-x64/cua-driver.exe`               | 33,989,968 | `343d6e7667e2851e3c914c43bbdc9589220c9369e686665595c49f868e185042` |
| `win32-x64/cua-driver-uia.exe`           | 22,693,200 | `66fe3ef9e929b5a608679d4c6590cbe49c16469708d8b4dfe9d52a15da802e8d` |
| `win32-x64/cua-cursor-theme.exe`         |  1,824,080 | `ba595af1c7659664806e1f2fcd39518eea0cac88675852c81059f9e93a568131` |
| `win32-x64/cua_driver_sdk.dll`           | 28,384,080 | `9728b9325a0b13dc7ae1de1af6b3a1319fa8b34757e0c93952b01f0a7f353165` |
| `win32-x64/cua_driver_node_runtime.node` |    637,776 | `0bac39c26d5789d7a656e1a05eb388c0ecfa6d8aa8564a3cf06e86231b6099a9` |
| `win32-x64/cua_driver_abi.h`             |      7,998 | `c17169f41da321baa5e7e953323c3ad660b00790176ba381e93189fba3506587` |

运行文件合计 `87,537,102` 字节。5 个 PE 文件（2 个 `.exe` helper、主 exe、
`.dll`、`.node`）经 `Get-AuthenticodeSignature` 检查均为 `Valid`，签名主题为
`CN="Cua AI, Inc.", O="Cua AI, Inc.", L="San Francisco", S="California", C="US"`。
`cua_driver_abi.h` 是头文件，不做 PE 签名检查，使用归档/清单 SHA-256 校验。

版本验证：在官方归档直接解压的目录执行 `cua-driver.exe --version`，输出
`cua-driver 0.73.7`，退出码 0。本次没有启动 daemon，也没有执行任何桌面
自动化命令。

### 上游证据与许可证（`resources/cua-driver/` 相对路径）

| 相对路径                                                                    |        字节数 | SHA-256                                                            | 来源 URL                                                                                                                 |
|-------------------------------------------------------------------------|-----------:|--------------------------------------------------------------------|------------------------------------------------------------------------------------------------------------------------|
| `upstream/cua-driver-rs-0.73.7-windows-x86_64-binary.zip`               | 33,202,254 | `6c631eabe1504c613d16567a2df245c441a7f37f11ca7818416e5085f9b2d8c3` | <https://github.com/trycua/cua/releases/download/cua-driver-rs-v0.73.7/cua-driver-rs-0.73.7-windows-x86_64-binary.zip> |
| `upstream/cua-driver-rs-0.73.7-windows-x86_64-binary.zip.sigstore.json` |      8,733 | `b78d7ee9702aca599fbaea622eb79d5c32b48cc8fc0a1db769970cdbde6c6b92` | 同 Release 的 `.sigstore.json` 资产                                                                                        |
| `upstream/SHA256SUMS`                                                   |      2,111 | `442b419c7fa1c020ef4310887b8d944ece9fd255a23a2c6be587e9bffa40aa54` | 同 Release 的 `SHA256SUMS`                                                                                               |
| `upstream/SHA256SUMS.sigstore.json`                                     |      8,741 | `6c0b38857655b444c5b9932d1e92c446508195e10b732ea065b272e6d05c44f2` | 同 Release 的 `SHA256SUMS.sigstore.json`                                                                                 |
| `upstream/release-manifest.json`                                        |      8,963 | `5c98fa241aaef392215da07ebad9b0936155e38391737a0470c1e2857834562e` | 同 Release 的 `release-manifest.json`                                                                                    |
| `upstream/node-runtime-NOTICE.md`                                       |        862 | `6108c4abd38b0c7f1f1323b793a654123c3f049442f9232cbc9cc792107487c1` | <https://raw.githubusercontent.com/trycua/cua/cua-driver-rs-v0.73.7/libs/cua-driver/scripts/node-runtime-NOTICE.md>    |
| `LICENSE.md`                                                            |      1,069 | `c0779290c1d4783169aa3dbfb55feb505e563ef8a004bbf55298ceffcfbda8d9` | <https://raw.githubusercontent.com/trycua/cua/cua-driver-rs-v0.73.7/LICENSE.md>                                        |

许可证：

- Cua 仓库及本驱动归档：**MIT**，`LICENSE.md` 为 tag 原文，版权行为
  `Copyright (c) 2025 Cua AI, Inc.`。
- `win32-x64/cua_driver_node_runtime.node`：N-API 运行时基于 MPL-2.0 的
  `uniffi-bindgen-react-native` 组件，官方 NOTICE 已放入
  `upstream/node-runtime-NOTICE.md`，其中说明对应源码、构建脚本和 MPL-2.0
  链接。npm 原生包的许可证表达为 `MIT AND MPL-2.0`；本包保留两套许可证/notice。

清单 `resources/cua-driver/manifest.json` 包含：`version`、`platform`、
`versionCommand`/`versionOutput`、Release tag/发布时间/commit/URL、归档
`bytes`/`sha256`、MIT 许可证路径与哈希、MPL notice、6 个运行文件逐项
`path`/`bytes`/`sha256`、7 个证据文件逐项 `path`/`bytes`/`sha256`/`url`。
清单和证据中**没有密钥**。

## 3. 脚本行为

新增：

- `scripts/fetch-cua-driver.ps1`
- `scripts/verify-cua-driver.ps1`
- `resources/cua-driver/README.md`
- `resources/cua-driver/.gitignore`（根 `.gitignore` 的 `*.exe`/`*.dll` 规则会
  忽略运行文件；此嵌套文件只放行清单中的 5 个 PE 文件，不改根规则）

`fetch-cua-driver.ps1`：

1. 固定版本、tag、commit、Release 时间和全部 7 个上游/许可证文件的可信 SHA-256
   及字节数；不信任网络返回的哈希。
2. 校验本地 `manifest.json` 的身份与来源字段；已有证据/归档文件先校验，不匹配
   时默认失败并提示 `-Force`，不会静默覆盖。
3. 所有新下载写到临时目录并立即校验大小与 SHA-256；任何一项失败即非零退出，
   目标目录不被改动。
4. 交叉核对 `SHA256SUMS` 中 Windows 资产一行与 `release-manifest.json` 的
   `version`/`tag`/`sha`/资产摘要。
5. 在解压前检查 zip 条目白名单（扁平、只允许清单中的 6 个文件名）；解压后逐项
   校验字节数与 SHA-256；运行临时解压目录的 `--version` 并比对固定输出。
6. 全部通过后才用“临时文件 + 原子移动”写入 `win32-x64/` 和证据文件；不删除
   目标目录中的未知文件，发现未知文件直接失败。
7. 最后调用 `verify`；失败非零退出。默认目录完整时不会访问网络。

`verify-cua-driver.ps1`（无网络、可离线执行）：

1. 对照脚本内固定可信值校验 manifest 的版本、平台、来源、许可证/notice、证据。
2. 校验 `LICENSE.md`、6 个证据文件的大小/SHA-256，以及 `SHA256SUMS` 和
   `release-manifest.json` 的一致性。
3. 校验 `win32-x64/` 恰好是清单中的文件集合（无缺失、无额外文件/目录）并逐一
   计算 SHA-256。
4. 重新读取原始 zip 内每个条目，确认其字节数与 SHA-256 和已安装同名文件一致。
5. 运行 `cua-driver.exe --version`（15 秒超时），要求输出
   `cua-driver 0.73.7` 且退出码 0。
6. 默认检查所有 PE 文件的 Authenticode 为 `Valid` 且签名者为
   `Cua AI, Inc.`；`-SkipSignatureCheck` 只跳过这一项，不跳过哈希/版本检查。

## 4. 实测结果

在仓库根目录，用 Windows PowerShell 5.1（`powershell.exe`）执行：

| 命令                                                                                              | 结果                                                                                                               |
|-------------------------------------------------------------------------------------------------|------------------------------------------------------------------------------------------------------------------|
| `powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File scripts/verify-cua-driver.ps1` | 7/7 检查通过，输出 `PASS: cua-driver 0.73.7 win32-x64; manifest, files, archive, version, and evidence verified.`，退出码 0 |
| `... -File scripts/fetch-cua-driver.ps1`                                                        | 无网络复用已校验文件，完成解压校验/版本检查并调用 `verify`，7/7 通过，退出码 0                                                                  |
| `... -File scripts/fetch-cua-driver.ps1 -Force`                                                 | 重新下载 7 个文件，全部 SHA-256/字节数校验通过，完成落盘与 `verify`，7/7 通过，退出码 0                                                        |
| 临时副本：给 `win32-x64/cua-driver.exe` 追加 1 字节后运行 `verify -Root <副本>`                                | 失败：`size mismatch ... expected 33989968, got 33989969`，退出码 1                                                     |
| 临时副本：把 manifest 的 `version` 改成 `0.0.0` 后运行 `verify -Root <副本>`                                  | 失败：`Manifest version is not 0.73.7`，退出码 1                                                                        |
| 临时副本：给 `upstream/...binary.zip` 追加 1 字节后运行 `fetch -Destination <副本>`                            | 失败：已有归档 `size mismatch ... expected 33202254, got 33202255`，退出码 1                                                |

负向测试都在 `tmp/` 下的临时副本中执行并已删除，没有改动仓库内正式资产。
本机没有 `pwsh`，因此只实测了 Windows PowerShell 5.1；未声称 PowerShell 7
已验证。`fetch` 开发中曾遇到 PS 5.1 `Expand-Archive` 要求 `.zip` 后缀的问题，
已改为保留下载文件扩展名并复测通过。

## 5. 未完成项、边界与风险

1. **未接入产品构建/安装/更新流程**：本次只交付资产、manifest、脚本和报告。
   installer、workflow、ASAR/打包配置、签名/公证未改，需要上层集成方引用
   `resources/cua-driver/win32-x64/` 并随包分发许可证/notice。
2. **未做上层 CuaHost 安全接入**：本次没有实现或验证显式启用开关、
   `ConsentPrompt` 用户同意流程、会话授权、进程树清理、崩溃回收、IPC 访问
   控制。执行真实桌面操作前必须由产品宿主承担这些边界；建议默认关闭，且
   不要提供无人值守的任意命令入口。
3. **未执行功能级/自动化验证**：没有启动 `serve`/`mcp` daemon，没有执行
   `call`、`doctor`、`autostart`、`update` 等命令，也没有验证 UIA helper 或
   cursor helper 的真实桌面交互。本次只验证了主 exe 的 `--version`、文件哈希
   和 PE Authenticode。
4. **Sigstore 未独立密码学验证**：本机没有 `cosign`；`gh attestation verify`
   对该 Release 资产查询 GitHub attestations API 返回 404（该 Release 发布的是
   `.sigstore.json` bundle，不是 GitHub artifact attestation）。bundle 与
   证书身份信息已保留，归档 SHA-256 已与 Release 自带校验和/清单交叉一致，
   Authenticode 也已直接验证；如发布流程要求，应在有 `cosign` 的构建环境补
   `cosign verify-blob` 步骤。
5. **未做漏洞/CVE 审计**：只做来源、完整性、版本与许可证核对。`0.73.7` 发布
   于 `2026-12-08`，调研时上游最新已是 `0.90.0`；产品选择固定旧版，应另外
   评估安全修复和升级策略。
6. **仓库体积增加**：运行文件 `87,537,102` 字节 + 证据/许可证
   `33,232,733` 字节 = `120,769,835` 字节（约 115.2 MiB）的二进制/归档
   进入工作树；提交前请确认仓库对二进制资产的接受度。未执行 commit。
7. **Authenticode 检查依赖执行环境**：默认 `verify` 需要 Windows 信任链和
   吊销/时间戳检查能力；在离线受限环境可用 `-SkipSignatureCheck`，但那会
   降低验证强度。受限环境应改用预先生成的签名证据或独立验证器，而不是把
   跳过签名当作正常发布路径。
8. **只使用官方来源**：没有使用第三方 fork、来源不明二进制或重新编译产物。
   PyPI wheel 只核查元数据，未下载；如果后续改为从 PyPI 取二进制，需要另做
   归档/哈希与许可证审查并更新固定值。
