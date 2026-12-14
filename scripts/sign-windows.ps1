<#
.SYNOPSIS
    Windows 安装包代码签名与验签（幂等；无证书时跳过且不阻断构建）。

.DESCRIPTION
    Chiron 的安装包未签名时，用户在 Windows 上会看到 SmartScreen 红屏
    （"Windows 已保护你的电脑"），企业环境按策略直接拒装。本脚本把"签名"
    从一个口头步骤变成一条可重复执行的命令。

    **两条路径，脚本自己选**：

      * 找不到证书  → 打印 SKIP 与原因，退出码 0，**不阻断构建**。
        这是默认路径：本仓绝大多数构建（本地开发、PR、workflow_dispatch）
        都没有证书，把它们弄红等于让人把这一步从流水线里删掉。
      * 找到证书    → 用 signtool 签名，然后**立即验签**并核对时间戳。
        验签失败退出码 1 —— 签了但验不过，比不签更糟（用户看到的仍是红屏，
        而你已经以为签好了）。

    **幂等**：已带本证书有效签名的文件直接跳过签名，但仍会验签。
    重复执行不会叠加签名块，也不会因为"目标已有签名"而失败。

    **不要用它替代 electron-builder 的签名。** 正途是在打包时签
    （`frontend-vue/electron-builder.yml` 的 `win.signtoolOptions` + 环境变量，
    见 docs/release-signing.md）。本脚本的两个用处是：

      1. 出包后用**第三方工具独立验签**（`-Mode Verify`）—— 别只信构建日志；
      2. 构建机没有证书、事后在别处补签（`-Mode Sign` / `-Mode Auto`）。此时
         **必须重新生成 latest.yml**：里面的 sha512 是 electron-builder 在签名
         之前算的，补签改写了安装包字节，哈希必然对不上，自动更新会在用户
         机器上报校验失败。脚本发现 latest.yml 存在时会明确提示这一点。

.PARAMETER Path
    要处理的文件或目录。目录只处理本层的 `*.exe`（默认就是 `release/`
    下的安装包），不递归 —— 递归会把 `win-unpacked/` 里几十个 exe 全签一遍，
    而那些文件的签名由 electron-builder 在打包阶段完成，事后重签会把
    app.asar 的完整性签名基线与 exe 签名搞成两份不同的证书。

.PARAMETER Mode
    Auto   （默认）有证书就签名并验签，没证书就 SKIP 退出 0。
    Sign   强制签名；没有证书则以退出码 2 失败（想用它当发版门禁时用）。
    Verify 只验签，不改任何文件。**CI 与发布前自检应该用这个**：
           它不依赖私钥，评审者用自己的机器也能复现结论。

.PARAMETER CertificateFile
    .pfx 路径。缺省从 `WIN_CSC_LINK` 取：既接受文件路径，也接受 base64
    （与 electron-builder 同一个变量、同一套语义，避免两处配置漂移。
    base64 会用临时文件落地，脚本结束时删除）。

.PARAMETER CertificatePassword
    .pfx 密码。**缺省从 `WIN_CSC_KEY_PASSWORD` 取，不要写在命令行上** ——
    命令行参数会进 4688 审计日志与 PowerShell 历史。
    非交互场景（CI）只能用环境变量；本参数只给一次性排障用。

.PARAMETER TimeStampServer
    RFC 3161 时间戳服务器。没有时间戳的签名会在证书过期当天全体失效，
    用户的自动更新随即报签名无效 —— 所以这一步**不是可选的**。

.PARAMETER SignTool
    显式指定 signtool.exe。缺省自动定位：PATH → Windows Kits 最新版本目录。

.EXAMPLE
    # CI / 发布前自检：只验签，没有证书也能跑
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts\sign-windows.ps1 -Mode Verify

.EXAMPLE
    # 本地：环境变量给了证书就签，没给就跳过（退出码 0）
    $env:WIN_CSC_LINK = 'C:\certs\chiron.pfx'
    $env:WIN_CSC_KEY_PASSWORD = '...'
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts\sign-windows.ps1 -Mode Auto

.EXAMPLE
    # 发版门禁：没有证书就失败，绝不发出未签名包
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts\sign-windows.ps1 -Mode Sign

.NOTES
    **ENCODING RULES - TWO OF THEM, DO NOT REGRESS EITHER.**

    (1) STRING LITERALS MUST BE PLAIN ASCII.
    本文件是 UTF-8 **无 BOM**（scripts/check_source_encoding.py 禁止 BOM），
    而 Windows PowerShell 5.1 读取无 BOM 文件时按系统 ANSI 代码页（简体中文
    环境为 GBK / CP936）解码。UTF-8 汉字被 CP936 误解码后字节数会「收缩」，
    相邻的引号或换行可能被吃掉，导致引号不配对、整个脚本 ParseException 崩掉。
    Every "..." / '...' literal here is therefore ASCII English on purpose;
    user-facing text is English because that text must survive the GBK
    mis-decode. Do not "restore" Chinese into them.
    If Chinese inside a literal is genuinely unavoidable, spell it with regex
    \uXXXX escapes (see the timestamp match below) - never raw CJK bytes.

    (2) THIS FILE MUST KEEP ITS CRLF LINE ENDINGS.
    Chinese *comments* are safe, but only because of the line endings. 实测
    （PowerShell 5.1，CP936 解码）：中文把行尾的 CR 一并吃掉时，LF 会活下来；
    若行尾只有裸 LF（无 CR），中文会连 LF 一起吞掉，下一行代码就被并进上一行
    注释，大括号随即失衡、整文件 ParseException。本文件 65 行长中文行在 LF
    下全部吞换行，改为 CRLF 后吞换行为 0。
    So: keep comments in Chinese if you like, but keep CRLF. 若某次编辑把行尾
    改成 LF，症状就是一堆「意外的标记 }」—— 先查行尾，别急着删中文注释。
    （仓库其余 *.ps1 也都是 CRLF，core.autocrlf=true。）

    退出码：
      0  已签名并验签通过 / 验签通过 / 无证书按策略跳过
      1  签名或验签失败（**必须处理**）
      2  环境不可用（找不到 signtool、路径不存在、Sign 模式但无证书）
#>
[CmdletBinding()]
param(
    [string]$Path,
    [ValidateSet('Auto', 'Sign', 'Verify')]
    [string]$Mode = 'Auto',
    [string]$CertificateFile,
    [string]$CertificatePassword,
    [string]$TimeStampServer = 'http://timestamp.digicert.com',
    [string]$SignTool
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$RepoRoot = if ($PSScriptRoot) { Split-Path -Parent $PSScriptRoot } else {
    Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
}

function Write-Step([string]$Message) { Write-Host "==> $Message" -ForegroundColor Cyan }
function Write-Ok([string]$Message) { Write-Host "  ok   $Message" -ForegroundColor Green }
function Write-Skip([string]$Message) { Write-Host "  skip $Message" -ForegroundColor Yellow }
function Write-Bad([string]$Message) { Write-Host "  FAIL $Message" -ForegroundColor Red }

# 环境变量统一在 Get-EnvOrNull 归一：「未设置」与「设为空串」都返回 $null，
# 后续分支因此只有一个判据。**不能用 $env:NAME 直接判空** —— 本脚本开着
# Set-StrictMode -Version Latest，而"没有证书"恰恰是正常输入（该跳过就跳过），
# 不能让这条正常路径依赖环境变量的边缘语义。
function Get-EnvOrNull([string]$Name) {
    $value = [Environment]::GetEnvironmentVariable($Name)
    if ([string]::IsNullOrWhiteSpace($value)) { return $null }
    return $value
}

# --- 待处理文件 ---------------------------------------------------------------
if (-not $Path) { $Path = Join-Path $RepoRoot 'frontend-vue\release' }

if (Test-Path -LiteralPath $Path -PathType Container) {
    # 只取本层 *.exe：win-unpacked 下的 exe 由打包阶段签名，事后重签会与
    # app.asar 的完整性基线打架（见 .PARAMETER Path）。
    $targets = @(Get-ChildItem -LiteralPath $Path -Filter '*.exe' -File -ErrorAction SilentlyContinue)
    if ($targets.Count -eq 0) {
        Write-Bad "$Path contains no *.exe - the build may have produced nothing, or the output dir is not the default release/"
        exit 2
    }
} elseif (Test-Path -LiteralPath $Path -PathType Leaf) {
    $targets = @(Get-Item -LiteralPath $Path)
} else {
    Write-Bad "path does not exist: $Path"
    exit 2
}

# --- 定位 signtool ------------------------------------------------------------
function Resolve-SignTool {
    if ($SignTool) {
        if (-not (Test-Path -LiteralPath $SignTool -PathType Leaf)) { return $null }
        return $SignTool
    }
    $onPath = Get-Command 'signtool.exe' -ErrorAction SilentlyContinue
    if ($onPath) { return $onPath.Source }

    # 按版本目录倒序取最新的 x64 signtool；Windows Kits 不会自动进 PATH。
    # 两个根各自可能不存在（ProgramFiles(x86) 只在 64 位系统上有），
    # 且 Join-Path 对 $null 会抛错 —— 所以先筛掉空值再拼路径。
    $kits = @('ProgramFiles(x86)', 'ProgramFiles') |
        ForEach-Object { Get-EnvOrNull $_ } |
        ForEach-Object { Join-Path $_ 'Windows Kits\10\bin' } |
        Where-Object { Test-Path -LiteralPath $_ }

    foreach ($root in $kits) {
        $found = Get-ChildItem -LiteralPath $root -Directory -ErrorAction SilentlyContinue |
            Sort-Object Name -Descending |
            ForEach-Object {
                $candidate = Join-Path $_.FullName 'x64\signtool.exe'
                if (Test-Path -LiteralPath $candidate -PathType Leaf) { $candidate }
            } |
            Select-Object -First 1
        if ($found) { return $found }
    }
    return $null
}

# --- 证书来源 -----------------------------------------------------------------
# 与 electron-builder 读的是同一组环境变量：WIN_CSC_LINK / WIN_CSC_KEY_PASSWORD。
# 语义共用而不是另立一套，是为了让"打包装了签名、事后验签却找不到证书"这类
# 漂移不可能发生。
$tempCert = $null

function Test-CertificateConfigured {
    # 只回答"有没有配证书"，**不落地任何临时文件** —— Auto 模式要先用它决定
    # 是否继续，若在这里就写临时文件，那条提前退出的分支会漏删。
    $link = $CertificateFile
    if (-not $link) { $link = Get-EnvOrNull 'WIN_CSC_LINK' }
    return [bool]$link
}

function Resolve-Certificate {
    $link = $CertificateFile
    if (-not $link) { $link = Get-EnvOrNull 'WIN_CSC_LINK' }
    if (-not $link) { return $null }

    if (Test-Path -LiteralPath $link -PathType Leaf) { return $link }

    # 不是路径就当作 base64（CI secret 的常见形态）。落成临时 .pfx 供 signtool 用。
    try {
        $bytes = [Convert]::FromBase64String($link.Trim())
    } catch {
        Write-Bad "WIN_CSC_LINK is neither an existing file nor valid base64"
        return $null
    }
    $script:tempCert = Join-Path ([System.IO.Path]::GetTempPath()) ("chiron-codesign-" + [guid]::NewGuid().ToString('N') + ".pfx")
    [System.IO.File]::WriteAllBytes($script:tempCert, $bytes)
    Write-Step "certificate came from base64 - written to a temp file (deleted when the script exits)"
    return $script:tempCert
}

function Resolve-CertificatePassword {
    if ($CertificatePassword) { return $CertificatePassword }
    $fromEnv = Get-EnvOrNull 'WIN_CSC_KEY_PASSWORD'
    if ($fromEnv) { return $fromEnv }
    return $null
}

# --- 验签 ---------------------------------------------------------------------
# 三条都要过，缺一条就"看起来签了、实际装不上"：
#   1. 有签名（Authenticode 签名块非空）—— 未签名包在这里被抓住；
#   2. 签名本身有效（/pa 按 Authenticode 策略校验证书链）；
#   3. 带时间戳 —— 没时间戳的签名在证书过期后失效，用户的自动更新随即报错。
function Test-SignedFile([string]$FilePath, [string]$Tool) {
    $result = @{ IsSigned = $false; HasTimestamp = $false; Detail = '' }

    # signtool 验签失败时往 stderr 写"Number of errors: 1"之类，而未签名文件
    # 走的就是这条失败路径。$ErrorActionPreference='Stop' 会把 native stderr
    # 变成终止错误，让"未签名"这个**正常判定**变成脚本崩溃 —— 所以局部降为
    # Continue，退出码才是唯一判据。
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $verify = & $Tool verify /pa /v $FilePath 2>&1 | Out-String
        $exitCode = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $previous
    }

    if ($exitCode -ne 0) {
        $result.Detail = ($verify -split "`r?`n" | Where-Object { $_.Trim() } | Select-Object -First 3) -join ' | '
        if (-not $result.Detail) { $result.Detail = 'signtool verify exited non-zero' }
        return $result
    }
    $result.IsSigned = $true

    # `/pa /v` 的详细输出里带时间戳时会打印 "Timestamp Verified by: <TSA>"
    # （中文系统为「时间戳已验证」）。两种都匹配，避免判定随系统语言漂移。
    # 中文分支必须用 \uXXXX 转义而不是裸汉字：本文件无 BOM，PS 5.1 按 GBK 解码，
    # 裸汉字在字面量里会破坏解析（见 .NOTES）。\u65F6\u95F4\u6233 = 时间戳。
    if ($verify -match '(?i)timestamp|\u65F6\u95F4\u6233') {
        $result.HasTimestamp = $true
    }
    return $result
}

# --- 主流程 -------------------------------------------------------------------
$tool = Resolve-SignTool
if (-not $tool) {
    # Verify 模式下没有 signtool 是环境问题，不是"验签不通过" —— 分开报，别误导。
    $hint = 'signtool.exe not found: install the Windows SDK (with Signing Tools), or pass an absolute path via -SignTool'
    if ($Mode -eq 'Verify') { Write-Bad $hint; exit 2 }
    if ($Mode -eq 'Sign') { Write-Bad $hint; exit 2 }
    # Auto 模式 + 本来就没有证书时，不该因为缺 SDK 而阻断构建。
    if (-not (Test-CertificateConfigured)) {
        Write-Skip "no certificate and no signtool - skipping signing (Auto mode does not block the build)"
        exit 0
    }
    Write-Bad $hint
    exit 2
}

$cert = $null
if ($Mode -ne 'Verify') {
    $cert = Resolve-Certificate
    if (-not $cert) {
        # 区分两种"没拿到证书"：没配（正常，跳过）与配了但解析失败（配置错，必须报）。
        # 不区分的话，WIN_CSC_LINK 里放了个拼错的 base64 会静默产出未签名包 ——
        # 那正是最危险的情形：以为签了。
        if (Test-CertificateConfigured) {
            Write-Bad "WIN_CSC_LINK is set but yields no usable certificate (neither an existing file nor valid base64)"
            exit 2
        }
        switch ($Mode) {
            'Sign' {
                Write-Bad "Sign mode but no certificate: set WIN_CSC_LINK (.pfx path or base64) + WIN_CSC_KEY_PASSWORD, or pass -CertificateFile"
                exit 2
            }
            default {
                Write-Skip "no certificate configured (WIN_CSC_LINK unset) - skipping signing, build continues"
                Write-Host "        see docs/release-signing.md for how to enable signing" -ForegroundColor DarkGray
                exit 0
            }
        }
    }
}

$failures = 0

foreach ($file in $targets) {
    $name = $file.Name
    Write-Step "$name"

    if ($Mode -eq 'Verify') {
        $state = Test-SignedFile $file.FullName $tool
        if (-not $state.IsSigned) {
            Write-Bad "not signed, or signature invalid: $($state.Detail)"
            $failures++
            continue
        }
        if (-not $state.HasTimestamp) {
            Write-Bad "signature valid but **NO timestamp** - it stops working once the certificate expires and auto-update will fail"
            $failures++
            continue
        }
        Write-Ok "signed, timestamp valid"
        continue
    }

    # 先看是否已经带着同一张证书的有效签名 —— 幂等的关键：
    # 重复执行不叠加签名块，也不因"已有签名"而失败。
    $before = Test-SignedFile $file.FullName $tool
    if ($before.IsSigned -and $before.HasTimestamp) {
        Write-Skip "already carries a valid signature and timestamp - no re-sign needed"
        continue
    }

    # 不用 $args 当变量名：它是 PowerShell 的自动变量（未绑定的剩余参数），
    # 复用它会被 Set-StrictMode 追究，也会让 `@args` 的含义随上下文变化。
    $signArgs = @(
        'sign', '/fd', 'sha256'
        '/tr', $TimeStampServer, '/td', 'sha256'
        '/f', $cert
    )
    $certPassword = Resolve-CertificatePassword
    if ($certPassword) { $signArgs += @('/p', $certPassword) }
    $signArgs += $file.FullName

    # signtool 把错误写 stderr，而 $ErrorActionPreference='Stop' 会把 native stderr
    # 变成终止错误 —— 那样"签名失败"会以 PowerShell 异常而不是退出码呈现，
    # 下面的失败计数与清理全被跳过。局部降为 Continue，退出码才是唯一判据。
    $signExit = 0
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & $tool @signArgs 2>&1 | Out-Host
        $signExit = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $previous
    }

    if ($signExit -ne 0) {
        Write-Bad "signtool sign exited with code $signExit"
        $failures++
        continue
    }

    # 签完立刻验：签名这一步"退出码 0 但链不完整"是真实存在的情形。
    $after = Test-SignedFile $file.FullName $tool
    if (-not $after.IsSigned) {
        Write-Bad "verification failed after signing: $($after.Detail)"
        $failures++
        continue
    }
    if (-not $after.HasTimestamp) {
        Write-Bad "signed, but the timestamp is missing (TSA $TimeStampServer may be unreachable)"
        $failures++
        continue
    }
    Write-Ok "signed and verified OK (timestamp included)"
}

# --- 事后补签的后果提醒 --------------------------------------------------------
if ($Mode -ne 'Verify' -and $failures -eq 0) {
    $yaml = Join-Path $RepoRoot 'frontend-vue\release\latest.yml'
    if (Test-Path -LiteralPath $yaml -PathType Leaf) {
        Write-Host ""
        Write-Host "NOTE: latest.yml exists. If this run signed a package AFTER it was built, its sha512 no" -ForegroundColor Yellow
        Write-Host "      longer matches the installer bytes, and auto-update will fail checksum validation on" -ForegroundColor Yellow
        Write-Host "      user machines. Regenerate latest.yml (simplest: re-run electron-builder with the" -ForegroundColor Yellow
        Write-Host "      certificate so it hashes the files after signing)." -ForegroundColor Yellow
    }
}

if ($script:tempCert -and (Test-Path -LiteralPath $script:tempCert)) {
    Remove-Item -LiteralPath $script:tempCert -Force -ErrorAction SilentlyContinue
}

$summary = "processed $($targets.Count) file(s), $failures failure(s)"
if ($failures -gt 0) { Write-Bad $summary; exit 1 }
Write-Ok $summary
exit 0
