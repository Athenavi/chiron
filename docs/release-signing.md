# Windows 代码签名与验签

未签名的 NSIS 安装包在 Windows 上会触发 SmartScreen 红屏（「Windows 已保护你的电脑」）。
用户要连点两层「更多信息 → 仍要运行」才能装，企业环境里的应用控制策略直接拒装，
而 Chiron 的定位正是「可私有化部署」。所以这不是「少一道保险」，是**装不上**。

本文只讲**Windows** 安装包的代码签名。本仓只发行 Windows x64 安装包，
macOS 公证与 Linux 签名不在范围内（见 `frontend-vue/electron-builder.yml` 头部）。

配置落在两处，都在仓库里，都默认**不启用**：

- `frontend-vue/electron-builder.yml` 的 `win.signtoolOptions` —— 打包时签名；
- `scripts/sign-windows.ps1` —— 出包后独立验签，或事后补签。

## 1 证书类型

| 类型 | 私钥位置 | 签发周期 | SmartScreen | 适合谁 |
| --- | --- | --- | --- | --- |
| 自签名 | 自己生成，本机（或 GitHub secret） | 自己定（脚本默认 3 年） | **不能消除红屏**；用户导入 `.cer` 后安装才显示可信发布者 | 没有 CA 证书 / 不提交实名信息时的流程验证与内部分发（第 3 节路径 D） |
| OV（Organization Validation） | `.pfx` 文件，可导入 CI | 1–3 年 | **需要累积声誉**：新证书前几百次下载仍可能弹红屏，之后转绿 | 公开分发但预算有限 |
| EV（Extended Validation） | 硬件令牌 / HSM，**不能导出成 .pfx** | 1–3 年 | **立即绿屏**，无需累积声誉 | 企业客户、要卖给人的商业发行 |

三个容易踩的误区：

1. **自签名不能消除红屏。** 它保证的是「安装包完整、由持有该私钥的人签发」以及
   「签名流程通了」，不是「陌生用户能装」：终端用户要手动导入公钥证书
   （第 3 节路径 D），SmartScreen 仍可能警告。面向公众发版要彻底解决安装体验，
   仍需 OV/EV。
2. **OV 不是「签了就不弹」。** 声誉绑定证书，换证书要从头累积 —— 所以 OV 证书
   到期前要提前续，别等过期重签，那等于把声誉清零。
3. **EV 的私钥拿不到文件。** 它在 U 盾/HSM 里，CI 上要么接云签名服务
   （Azure Trusted Signing 等），要么在一台插着令牌的机器上出包。
   本文档的 `.pfx` 路径覆盖的是 OV；EV 走 `certificateSubjectName`、且必须在
   装着令牌的 Windows 上构建（第 3 节路径 C）。

## 2 环境变量

签名私钥**只能通过环境变量进构建**，不能写进 yml —— 有一个具体原因：
electron-builder 的宏展开对未定义的环境变量是**抛异常**而不是返回空
（`app-builder-lib` 的 `out/util/macroExpander.js`，`ERR_ELECTRON_BUILDER_ENV_NOT_DEFINED`）。
yml 里一旦写了 `${env.WIN_CSC_LINK}`，"没有证书"就从「跳过签名」变成「构建硬失败」，
PR 与本地构建全红。

| 变量 | 内容 | 谁读 |
| --- | --- | --- |
| `WIN_CSC_LINK` | `.pfx` 的路径，或 `.pfx` 的 base64（CI secret 形态） | electron-builder 与 `sign-windows.ps1`，语义一致 |
| `WIN_CSC_KEY_PASSWORD` | 该 `.pfx` 的密码 | 同上 |

两个变量**同时**给才有意义：只给 `WIN_CSC_LINK` 而不给密码，签名会失败在
`signtool` 那一步，而不是被跳过。

取名共用 electron-builder 的原生变量（而不是另立一套 `CHIRON_*`），是为了让
「打包装了签名、事后验签却找不到证书」这类漂移不可能发生。

`.pfx` 转 base64（PowerShell）：

```powershell
[Convert]::ToBase64String([IO.File]::ReadAllBytes('C:\certs\chiron-codesign.pfx')) |
    Set-Clipboard
```

## 3 四条启用路径

### 路径 A：环境变量 + `.pfx`（推荐，CI 用）

yml **不用改**，只要构建环境里有那两个变量。适合 OV 证书。

```powershell
$env:WIN_CSC_LINK = 'C:\certs\chiron-codesign.pfx'
$env:WIN_CSC_KEY_PASSWORD = '...'
cd frontend-vue
pnpm exec electron-builder --win --publish never
```

签成功了会看到 `signing with signtool.exe`；没有证书时是
`no code signing certificate configured, signing is skipped`（**不是错误**），
安装包照常产出，只是没签名。

### 路径 B：`.pfx` 落在固定路径（本地离线出包）

打开 `frontend-vue/electron-builder.yml` 里被注释掉的 `certificateFile`
那一行，密码仍走 `WIN_CSC_KEY_PASSWORD`。**不要**把密码写进 yml —— 那会被
提交进 git。

注意这一行一旦填了就要求文件真实存在：路径写错是硬失败，不是跳过。这是有意
的取舍 —— 配了证书却静默降级成未签名，是最坏的结果。

### 路径 C：EV 证书（令牌/HSM，装在本机证书存储）

只写 subject，私钥由 CSP 托管，yml 里没有秘密：

```yaml
win:
  signtoolOptions:
    certificateSubjectName: Chiron Technologies Co., Ltd.
```

`certificateSubjectName` 与 `certificateSha1` **只在 Windows 上有效**
（非 Windows 上 electron-builder 会报 `support only on Windows`），而且必须在
插着令牌的机器上构建。CI 想走 EV，通常要接云签名服务，那就换 `win.azureSignOptions`
而不是本节 —— 注意 `signtoolOptions` 与 `azureSignOptions` **互斥**，同时写会
默认走 Azure。

### 路径 D：自签名证书（没有 CA 证书时的 CI 全绿方案）

不想购买 / 申请 CA 证书、也不想提交任何个人或组织身份信息时使用。证书主体是
`CN=Chiron Self-Signed Code Signing`，不含任何个人资料；私钥只在本机与 GitHub
secrets 里。

1. 在仓库根生成（PowerShell 5.1 自带 `PKI` 模块；输出默认在
   `%USERPROFILE%\.chiron\codesign\`）：

   ```powershell
   powershell -NoProfile -ExecutionPolicy Bypass -File scripts/new-codesign-cert.ps1
   ```

   产物：
   - `chiron-selfsigned.pfx`：私钥 + 证书，**不要提交、注意备份**；
   - `chiron-selfsigned.cer`：公钥证书，分发给需要信任发布者的机器；
   - `password.txt`：pfx 密码，**不要提交**；`README.txt`：指纹与有效期。
   默认有效期 3 年；轮换用 `-Force`。

2. 提交 secrets（本机已 `gh auth login`，在仓库目录执行；Git Bash）：

   ```bash
   base64 -w0 ~/.chiron/codesign/chiron-selfsigned.pfx | gh secret set WIN_CSC_LINK -R Athenavi/chiron
   tr -d '\r\n' < ~/.chiron/codesign/password.txt | gh secret set WIN_CSC_KEY_PASSWORD -R Athenavi/chiron
   ```

3. CI 行为（`.github/workflows/desktop.yml` 已实现）：
   - `Prepare code signing certificate` 读证书后判断 `Subject == Issuer` —— 是自签
     时把公钥证书导出到 `$RUNNER_TEMP\codesign-selfsigned.cer` 并写入
     `GITHUB_ENV` 的 `CHIRON_CODESIGN_CERT`；正式 CA 证书不写（`Subject != Issuer`），
     现有行为不变。
   - `Trust self-signed code signing certificate` 在验签前用 `certutil -addstore -f Root`
     把该公钥证书加入 **runner 的** Root 存储（一次性 runner，job 结束即失效；
     `Import-Certificate` 与 .NET `X509Store.Add` 在 runner 上都会无限挂起，实测踩过，
     不能回退到它们；`certutil` 是纯命令行写入，该 step 另设 2 分钟超时），于是
     `Verify installer signature` 的 `signtool verify /pa` 与
     `sign-windows.ps1 -Mode Verify` 仍按最严格的链校验通过，没有放宽验签策略。
   - tag 发布的 `Require code signing certificate for tagged releases` 门禁照旧：
     缺 `WIN_CSC_LINK` / `WIN_CSC_KEY_PASSWORD` 依然拒绝出包。

4. 让终端用户信任（可选；否则安装包仍显示「未知发布者」）。普通用户 PowerShell：

   ```powershell
   Import-Certificate -FilePath .\chiron-selfsigned.cer -CertStoreLocation Cert:\CurrentUser\Root
   ```

   全机生效需要管理员 + `Cert:\LocalMachine\Root`。

**必须如实告知下载者的局限**：

- 自签证书**不能消除 SmartScreen 红屏**（没有公开信誉，也未经 CA 验证发布者身份）。
  它只保证「安装包确实由持有该私钥的人签发、打包后未被篡改」，适合内部工具、
  自用发布、以及让签名 / 验签流程在 CI 里真正跑通。
- 私钥与 `password.txt` 泄漏 = 别人可冒名签发安装包；`~/.chiron/codesign/` 不要入库、
  不要传公开网盘。
- 证书到期（默认 3 年）：已签名安装包带 RFC 3161 时间戳，到期后仍可验证；但**新的**
  构建需要重新生成证书并轮换两个 secrets，再重新分发 `.cer`。

## 4 无证书时的行为

这是这套配置的核心约束：**没有证书必须能正常构建。**

| 场景 | electron-builder | `sign-windows.ps1`（默认 `-Mode Auto`） |
| --- | --- | --- |
| 无证书 | 打日志 `signing is skipped`，出未签名包，退出码 0 | 打印 `skip 无证书`，退出码 0 |
| 有证书 | 打包时签名（含 RFC 3161 时间戳） | 签名并**立即验签**，失败退出码 1 |
| 证书配了但文件不存在 | **硬失败** | 退出码 2 |
| 有证书但时间戳服务器不可达 | 硬失败（不会静默降级） | 退出码 1 并点名 TSA |

`win.forceCodeSigning` 保持默认 `false`。想在发版流水线里把它变成 fail-closed
门禁（宁可出不了包，也不要发出一份用户装不上的包），把那一行加进 yml 即可；
**但不要默认打开** —— 那会让本地与 PR 构建全红。

时间戳 `rfc3161TimeStampServer` 不可省略：没有时间戳的签名在证书过期当天集体
失效，用户的自动更新随即报签名无效。

## 5 CI 接线（`.github/workflows/desktop.yml` 已落地）

`.github/workflows/desktop.yml` 的 build job 已按本节接线：job 级 `env` 暴露
`WIN_CSC_LINK` / `WIN_CSC_KEY_PASSWORD`，`Package desktop app` 之前有
`Prepare code signing certificate`、之后有 `Verify installer signature`，两者都带
`if: ${{ env.WIN_CSC_LINK != '' }}` —— 没配 secret 时整体跳过、照常出包。下面保留接线形状
与原因，改工作流时保持一致。

## 5.1 先在 build job 上声明一次环境变量

`if:` 里只能读 `env` 上下文，**读不到 `secrets`**，所以两个 secret 要先在 job 级
`env:` 里暴露一次。没有配 secret 的仓库里它们就是空串 —— 下面的 step 会各自跳过。

```yaml
  build:
    # ...现有的 runs-on / strategy / matrix / permissions 不动...
    env:
      # 未配置 secret 时为空串，下方签名相关 step 因此整体跳过（不配也能出包）。
      WIN_CSC_LINK: ${{ secrets.WIN_CSC_LINK }}
      WIN_CSC_KEY_PASSWORD: ${{ secrets.WIN_CSC_KEY_PASSWORD }}
```

## 5.2 签名相关 step（`Package desktop app` 本身不动）

`Prepare code signing certificate` 插在 `Package desktop app` **之前**；
`Verify installer signature` 插在它**之后** —— 验签必须发生在出包之后。

```yaml
      # 把 base64 证书落成真实文件。为什么不直接把 base64 交给 signtool：
      # 后者只认文件路径；这里转一次，后续所有步骤都拿同一个路径。
      - name: Prepare code signing certificate
        if: ${{ env.WIN_CSC_LINK != '' }}
        shell: pwsh
        run: |
          $pfx = Join-Path $env:RUNNER_TEMP 'codesign.pfx'
          [IO.File]::WriteAllBytes($pfx, [Convert]::FromBase64String($env:WIN_CSC_LINK))
          "WIN_CSC_LINK=$pfx" | Out-File -FilePath $env:GITHUB_ENV -Append -Encoding utf8

      - name: Package desktop app
        working-directory: frontend-vue
        run: pnpm exec electron-builder --${{ matrix.platform }} --publish never
        env:
          GH_TOKEN: ${{ secrets.GITHUB_TOKEN }}

      # 出包后独立验签。**没有证书时不能跑**（必然红）—— 所以带 if。
      # 它抓的是「构建日志说签名成功、实际装上去仍然红屏」这一类问题：
      # 证书链不完整、或时间戳缺失。
      - name: Verify installer signature
        if: ${{ env.WIN_CSC_LINK != '' }}
        shell: pwsh
        run: ./scripts/sign-windows.ps1 -Mode Verify
```

`Package desktop app` 那一步**不需要**再写 `env:` —— 证书已由上面的 step 通过
`GITHUB_ENV` 导出，electron-builder 从进程环境读 `WIN_CSC_LINK` /
`WIN_CSC_KEY_PASSWORD`，与 `sign-windows.ps1` 读的是同一组变量。

`Verify installer signature` 的默认工作目录是仓库根，脚本内部按
`frontend-vue/release/*.exe` 定位产物，**不需要** `working-directory`。
它需要 `signtool.exe`：`windows-latest` 镜像自带 Windows SDK，PATH 里就有；
找不到时脚本会以退出码 2 报「环境不可用」（而不是含糊地说验签失败）。

走路径 D 的自签证书时，`Prepare code signing certificate` 会额外导出公钥证书并写入
`GITHUB_ENV` 的 `CHIRON_CODESIGN_CERT`；yml 在 `Verify installer signature` 之前
插入 `Trust self-signed code signing certificate`（条件同样是
`if: ${{ env.WIN_CSC_LINK != '' }}`，没有该变量时直接空操作），用
`certutil -addstore -f Root` 把公钥证书加入 runner 的 Root 存储（`Import-Certificate`
与 .NET `X509Store.Add` 在无交互 runner 上都会挂起，不要用；该 step 设 2 分钟超时）。
这一步只对自签证书生效，正式 CA 证书不会设置 `CHIRON_CODESIGN_CERT`，
验签策略仍是 `signtool verify /pa`。

还没拿到证书时，可以先只加 `Verify installer signature` 并带上
`continue-on-error: true` 观察一段时间：它会持续告诉你产物是否未签名，
但不阻断出包。

## 6 验签

三条都要过，缺一条就是「看起来签了、实际还红屏」：

```powershell
# 1) 有签名 + 链有效（/pa 按 Authenticode 策略校验证书链）
signtool verify /pa frontend-vue\release\Chiron-*-win-x64.exe

# 2) 带时间戳（详细输出里找 "Timestamp Verified by" /「时间戳已验证」）
signtool verify /pa /v frontend-vue\release\Chiron-*-win-x64.exe

# 3) 上面两条合并成一条命令：
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\sign-windows.ps1 -Mode Verify
```

`-Mode Verify` 的退出码：`0` 全部通过；`1` 有文件未签名/签名无效/无时间戳；
`2` 环境不可用（找不到 `signtool.exe`、产物目录为空）。它**不需要私钥**，
所以评审者用自己的机器就能复现结论 —— 别只信构建日志。

手工看签名块（不依赖 signtool）：

```powershell
Get-AuthenticodeSignature frontend-vue\release\Chiron-*-win-x64.exe |
    Format-List Status, StatusMessage, SignerCertificate, TimeStamperCertificate
```

`Status` 是 `Valid` 且 `TimeStamperCertificate` 非空才算合格。`Status` 为
`NotSigned` 就是未签名；`HashMismatch` 表示文件在签名之后被改过 —— 补签后没重算
`latest.yml` 就会走到这一步。

## 7 事后补签的陷阱

`latest.yml` 里的 `sha512` 是 electron-builder 在**签名之后**算的。用
`scripts/sign-windows.ps1` 在打包后补签会改写安装包字节，哈希随之失效，
**自动更新在用户机器上报校验失败**（下载完整、校验不过，反复重试）。

正确顺序是：**先有证书，再打包** —— 让 electron-builder 在同一次运行里完成
签名与哈希计算。补签不可避免时（证书在另一台机器上），补签后必须重新生成
`latest.yml`；最省事的做法是带证书重跑一次 electron-builder。
`sign-windows.ps1` 发现 `latest.yml` 存在时会打印这条警告。

## 8 发布前检查清单

- [ ] `pnpm exec electron-builder` 的日志里有 `signing with signtool.exe`，**没有**
      `signing is skipped`
- [ ] `./scripts/sign-windows.ps1 -Mode Verify` 退出码 0
- [ ] `Get-AuthenticodeSignature` 的 `Status` 为 `Valid`、`TimeStamperCertificate` 非空
- [ ] 若本次是补签：`latest.yml` 已重新生成，且 `sha512` 与安装包字节一致
- [ ] 在一台干净的 Windows 上双击安装，**没有** SmartScreen 红屏
- [ ] 最后才执行 `python scripts/publish_release.py <tag> --yes` 把草稿转为公开
      （该脚本刻意保持 `draft: true`，就是为了让「签名确认」这一步有地方发生）

## 9 自动更新签名（Ed25519，与 Authenticode 独立）

自动更新启动安装器前的门禁（H45）要求：

- 客户端内嵌公钥：`frontend-vue/electron/update-pubkey.cjs`（Ed25519 SPKI DER 的 base64）；
- Release 上安装包旁的 `<installer>.sig` 资产（安装包字节的 Ed25519 签名，base64）；
- 客户端下载 `.sig` 到 `job.signature`，与内嵌公钥、安装包的 sha512 一起校验通过才启动安装器。

生成密钥对（离线，一次）：

```bash
node scripts/generate-update-key.mjs
```

- `publicKeyBase64` 写入 `frontend-vue/electron/update-pubkey.cjs`；
- `privateKeyBase64` 只配置成 GitHub Actions Secret `CHIRON_UPDATE_SIGNING_KEY`（不写仓库）。

发布流水线：`desktop.yml` 的 `Sign update installer` 步骤在 electron-builder 出包后运行
`node scripts/sign-update.mjs --dir frontend-vue/release`，为每个 `*-win-x64.exe` 生成
`.exe.sig` 并随 artifact 上传；未配置 secret 时该步骤失败，拒绝产出无法自动安装的发布包。

本地签名验证：

```bash
CHIRON_UPDATE_SIGNING_KEY='<base64 pkcs8>' node scripts/sign-update.mjs --dir frontend-vue/release
node --test frontend-vue/electron/__tests__/update-signing.test.cjs
```

密钥轮换：换 `update-pubkey.cjs` 公钥 + 换 secret。旧客户端只认旧公钥，无法验证新密钥签出的包
—— 必须先发一版带新公钥、但用旧私钥签名的版本，让用户升级后再轮换私钥；
已经安装的旧版（没有内嵌公钥）只能手动安装一次带此功能的新版本。

## 9.1 增量更新清单（files.json）与回退

桌面端（仅 Windows x64 打包版）在完整安装包之外，还会机会性使用文件级增量更新：

- 发布资产：每个 Release 额外上传 `files.json`（schema 1）与 `files.json.sig`（同一把 Ed25519 私钥签名）；
  归档分片为 `Chiron-<version>-win-x64.files-*.zip`。
- 清单内容：`version` / `platform` / `arch` / `archives`（name、size）与 `files`
  （`path`、`size`、`sha256`、`archive`、`offset`、`csize`、`method`）。`offset`/`csize` 指向归档内
  **压缩数据**的字节区间，客户端按合并后的区间发 HTTP Range 请求，再 `inflateRaw` 解压并校验 sha256。
- 可选绑定字段（向后兼容旧清单）：
    - `releaseTag`：清单所属的 Release tag（`<version>` / `v<version>` / `V<version>`），
      客户端要求与候选 tag 和清单 `version` 一致，防止复用/移动 tag 时把别的版本资产当成本次清单；
    - `baseVersion`：清单基于哪个已安装版本构建，与当前运行版本不一致时客户端拒绝增量、回退完整包。
- 生成方式（构建流水线已自动传入 `--tag`）：

  ```bash
  node scripts/build-file-manifest.mjs --dir frontend-vue/release --version "$VERSION" --tag "$TAG"
  # 可选：--base-version <上一版本>，让清单只对特定基线生效
  ```

- 本地基线：只有 `chiron-updater.exe` 按已验签清单写下的 `owned: true` 基线才用于生成删除列表。
  刚用完整安装包升级或首次运行时，客户端会回查**当前运行版本**官方已验签的 `files.json` 重建
  `owned: true` 基线；取不到/验签失败则本次增量不可用，直接走完整安装包。
- 失败语义：验签失败、版本/平台/架构不符、下载区间校验失败、磁盘空间不足、安装目录不可写、
  文件被占用重试超时（约 14.5 秒）、更新器未留下结果等**任何**增量失败都会回退完整安装包，
  绝不阻塞完整更新流程，绝不在校验失败时继续应用。
- 回退与排障开关：`CHIRON_INCREMENTAL_DISABLED=1` 关闭增量；`CHIRON_INCREMENTAL_MAX_RATIO` 调整最大
  差异比例；`CHIRON_UPDATE_CHANNEL` / `CHIRON_UPDATE_WITHDRAWN` / `CHIRON_UPDATE_PIN` 由主进程环境变量
  控制渠道、撤回与钉版（不接受渲染层输入）；`CHIRON_UPDATE_PUBKEY` 仅在非打包环境或显式设置
  `CHIRON_UPDATE_ALLOW_PUBKEY_OVERRIDE=1` 时生效。
- 发布约束：tag 必须与 `package.json` 版本对应（`V<version>` / `v<version>` / `<version>`）；已发布
  tag 与其资产不得覆盖或替换（客户端会缓存 `files.meta.json`、按 sha256 校验 Range 缓存），
  撤回应通过 `CHIRON_UPDATE_WITHDRAWN` 或删除该 Release，而不是重传同名资产。

## 10 市场信任根（H51）

市场外部源 manifest 的签名验证使用**内置发布者信任根**：`internal/market/trust_root.go`
的 `DefaultTrustedKeys`（key_id → raw Ed25519 公钥 base64），默认 key_id 为
`chiron-publisher-2026`。它与第 9 节的桌面更新公钥是同一把发布者公钥
（`frontend-vue/electron/update-pubkey.cjs` 的 SPKI DER 去掉 12 字节前缀后的 raw 32 字节），
有单测钉住两者一致；因此市场包默认带可离线验证的发布者身份，而不是无信任根的 fail-closed 状态。

`MARKET_TRUSTED_KEYS`（`key_id=base64,key_id2=base64`）与内置表合并：

- 同名 `key_id` 覆盖内置值 —— 用于吊销（填一个非法公钥值，解析时会跳过该 key，签名条目随即被拒）；
- 新 `key_id` 追加为额外信任根（可预先下发下一把轮换公钥）。

签名覆盖 `sha256(manifest 字节)`（`internal/market/trust.go` 的 `VerifyManifestBytes`），
manifest 条目用 `signature: {key_id, value}` 指明 key。未知 `key_id` 一律拒绝（fail-closed）。

### 轮换流程

1. 生成新的 Ed25519 密钥对（离线），保留旧私钥用于过渡期签名；
2. 发一版客户端：`DefaultTrustedKeys` **同时**包含旧、新 `key_id → 公钥`，发布端仍用旧 key 签名；
   （旧客户端只认旧 key，不能直接切新 key 签名 —— 那会让旧客户端全部拒绝新 manifest）
3. 旧客户端淘汰后，发布端切换为新 key_id 签名；新客户端同时认新旧两把 key；
4. 确认不再有旧客户端请求后，从 `DefaultTrustedKeys` 删除旧 key_id 并销毁旧私钥；
5. 泄露/紧急吊销：不等发版，在 `MARKET_TRUSTED_KEYS` 里用同名 `key_id` 覆盖为非法值（如
   `chiron-publisher-2026=revoked`），解析时跳过该 key，所有使用该 key 签名的条目立刻被拒。
