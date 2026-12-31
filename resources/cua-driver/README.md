# cua-driver 0.73.7（win32-x64）内置资产

本目录是产品内置 `cua-driver 0.73.7` 的 Windows x64 资产包。二进制来自
`trycua/cua` 官方 GitHub Release，未重新编译、改名或修补；正式归档中的 6 个
文件全部原样保留在 `win32-x64/`。清单和脚本中不包含任何密钥、令牌或账户信息。

## 固定来源

- 项目：<https://github.com/trycua/cua>（MIT）
- Release：<https://github.com/trycua/cua/releases/tag/cua-driver-rs-v0.73.7>
- 发布时间：`2026-12-08T12:17:09Z`
- Release commit：`fb3fb6b9a05ac64c9a3775e226814aab2718a0c9`
- 归档：`cua-driver-rs-0.73.7-windows-x86_64-binary.zip`
    -
    URL：<https://github.com/trycua/cua/releases/download/cua-driver-rs-v0.73.7/cua-driver-rs-0.73.7-windows-x86_64-binary.zip>
    - 大小：`33,202,254` 字节
    - SHA-256：`6c631eabe1504c613d16567a2df245c441a7f37f11ca7818416e5085f9b2d8c3`

归档 SHA-256 同时匹配 Release 的 `SHA256SUMS` 与 `release-manifest.json`。
`upstream/` 还保留了 `SHA256SUMS`、`release-manifest.json` 及对应的 Sigstore
bundle；bundle 里的公开证书指向
`https://github.com/trycua/cua/.github/workflows/cd-rust-cua-driver.yml@refs/tags/cua-driver-rs-v0.73.7`，
commit 为上述 Release commit。脚本只校验这些证据文件的固定 SHA-256，不替代独立的
Sigstore 密码学验证。

官方 npm 包 `@trycua/cua-driver@0.73.7` 是 SDK，其 Python/Node 原生包**不包含**
`cua-driver.exe`（README 明确要求宿主另行打包可执行文件）。因此 exe 以 GitHub
Release 的 `-binary.zip` 为准；npm 的 win32-x64 原生包仅用于核对和取得
`node-runtime-NOTICE.md`。PyPI 也有官方 `cua-driver 0.73.7`（MIT），本次未把
wheel 作为 exe 的来源。

## Runtime 文件

| 相对路径                                     |        字节数 | SHA-256                                                            |
|------------------------------------------|-----------:|--------------------------------------------------------------------|
| `win32-x64/cua-driver.exe`               | 33,989,968 | `343d6e7667e2851e3c914c43bbdc9589220c9369e686665595c49f868e185042` |
| `win32-x64/cua-driver-uia.exe`           | 22,693,200 | `66fe3ef9e929b5a608679d4c6590cbe49c16469708d8b4dfe9d52a15da802e8d` |
| `win32-x64/cua-cursor-theme.exe`         |  1,824,080 | `ba595af1c7659664806e1f2fcd39518eea0cac88675852c81059f9e93a568131` |
| `win32-x64/cua_driver_sdk.dll`           | 28,384,080 | `9728b9325a0b13dc7ae1de1af6b3a1319fa8b34757e0c93952b01f0a7f353165` |
| `win32-x64/cua_driver_node_runtime.node` |    637,776 | `0bac39c26d5789d7a656e1a05eb388c0ecfa6d8aa8564a3cf06e86231b6099a9` |
| `win32-x64/cua_driver_abi.h`             |      7,998 | `c17169f41da321baa5e7e953323c3ad660b00790176ba381e93189fba3506587` |

5 个 PE 文件（`.exe`、`.dll`、`.node`）的 Authenticode 签名状态为 `Valid`，
签名者为 `CN="Cua AI, Inc.", O="Cua AI, Inc."`。`manifest.json` 是唯一文件
清单；`fetch` 和 `verify` 脚本还会把归档、发布校验和、许可证等钉死为可信根。

## 许可证

- `LICENSE.md`：Cua 项目的 MIT 许可证，来自 Release tag，原文未修改。
- `upstream/node-runtime-NOTICE.md`：`cua_driver_node_runtime.node` 使用的
  N-API 运行时基于 MPL-2.0 组件，其官方 NOTICE 原文；对应源码和构建脚本说明
  见该文件和 Release
  tag：<https://github.com/trycua/cua/blob/cua-driver-rs-v0.73.7/libs/cua-driver/scripts/node-runtime-NOTICE.md>。

## 校验

需要 Windows PowerShell 5.1 或兼容环境（本机在 Windows PowerShell 5.1 实测；
本机没有 `pwsh`，PowerShell 7 未实测）。在仓库根目录运行：

```powershell
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File scripts/verify-cua-driver.ps1
```

成功时以 `[7/7] PASS` 结束并返回 0；任何文件缺失、大小/SHA-256 不符、清单
被改动、归档内容不一致、版本输出不符或签名无效都会返回非零。`-Root` 可指定
另一份资产目录。`-SkipSignatureCheck` 只跳过 Authenticode 检查，哈希和其他
检查仍然执行。

`verify` 会检查：

1. 清单版本、来源、许可证和全部固定 SHA-256；
2. `LICENSE.md`、上游归档、`SHA256SUMS`、发布清单、NOTICE 等证据文件；
3. `win32-x64/` 恰好包含清单中的文件，且没有额外文件；
4. 每个已安装文件与原始 zip 内的同名条目逐字节一致；
5. `cua-driver.exe --version` 输出 `cua-driver 0.73.7`；
6. PE 文件的 Authenticode 签名有效且签名者为 Cua AI, Inc.

## 重新获取

```powershell
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File scripts/fetch-cua-driver.ps1

# 强制重新下载（仍然只在校验通过后落盘）
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File scripts/fetch-cua-driver.ps1 -Force
```

`fetch` 从不直接信任下载结果：每个下载先进入临时目录，按脚本内固定的
大小/SHA-256 校验；已有的固定证据文件不一致时默认直接失败，提示使用
`-Force`，不会静默覆盖。所有文件（包括 zip 成员白名单）检查通过后才用
临时文件 + 原子移动写入目标目录。它还会交叉核对 `SHA256SUMS`、
`release-manifest.json`，运行临时解压出的 `--version`，最后调用 `verify`；
任一步失败都返回非零。`fetch` 需要现有的 `manifest.json`（默认是仓库内这
一份），`-Destination` 指定的自定义目录也必须先有匹配的清单。默认目录下
没有缺失文件时不会访问网络。

## 打包与运行边界

- 本目录只提供**资产与清单**。`cua-driver` 是拥有桌面输入、截图、辅助功能
  等能力的高权限组件，不能让模型直接无约束启动。产品接入必须由上层
  `CuaHost` 显式启用，保留 `ConsentPrompt`（用户同意）门禁，并在宿主退出、
  取消、异常时清理整个进程树/会话；建议限制 IPC 访问并禁止任意命令注入。
- 本次只执行 `cua-driver.exe --version` 和 Authenticode/哈希检查，未执行
  `serve`、`mcp`、`call`、`autostart`、`update`、`doctor` 等会启动服务或
  改变系统状态的命令。
- 发布时应让驱动文件与主程序保持固定相对位置，不要放进 ASAR 等只读归档；
  如需对外发布安装包，仍须由发布流程完成自身签名/公证和许可证随附。
- 仓库根 `.gitignore` 忽略 `*.exe` 和 `*.dll`；本目录的 `.gitignore` 仅放行
  清单中的 5 个 PE 文件。修改清单或新增二进制时要同步该文件并用
  `git status --untracked-files=all -- resources/cua-driver` 确认它们可被跟踪。

完整调研、哈希与未完成项见 `reports/cua-driver-packaging-2026-12-31.md`。
