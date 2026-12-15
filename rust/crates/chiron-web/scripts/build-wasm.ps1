#requires -Version 5.1
<#
.SYNOPSIS
    chiron-web 的 wasm 构建脚本（输出 dist/：wasm + js 绑定 + index.html）。

.DESCRIPTION
    顶部变量集中了所有路径/名字，脚本正文不出现魔法路径。
    不启用 gpui-kit 的 web-threads 特性，也不需要 nightly / -Z build-std：
    目标保持 wasm32-unknown-unknown，用稳定工具链即可。

.EXAMPLE
    # PowerShell
    pwsh -File scripts/build-wasm.ps1
    # Git Bash
    powershell -File scripts/build-wasm.ps1 -BuildProfile dev

.NOTES
    输出目录默认 $env:CARGO_TARGET_DIR（未设置时用 rust/target）。
    任务约定的构建目录为 /tmp/gpui-wasm-spike/target：
      CARGO_TARGET_DIR=/tmp/gpui-wasm-spike/target cargo check -p chiron-web --target wasm32-unknown-unknown
    注意：在 PowerShell 里 CARGO_TARGET_DIR 必须是 Windows 路径（如 D:\tmp\gpui-wasm-spike\target），
    Git Bash 的 /tmp 写法只在 bash 里有效。
#>
[CmdletBinding()]
param(
    [ValidateSet('dev', 'release')]
    [string]$BuildProfile = 'release'
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# ---------------------------------------------------------------------------
# 集中配置：改这里即可，不要往脚本正文里塞路径/名字。
# 每项都对应 src/config.rs（或 web/index.html）里的常量，改一处要三处同步。
# ---------------------------------------------------------------------------
$CrateName          = 'chiron-web'              # config.rs: APP_NAME 的 crate 形态
$WasmTarget         = 'wasm32-unknown-unknown'  # config.rs: WASM_TARGET
$WasmArtifactStem   = 'chiron_web'              # config.rs: WASM_ARTIFACT_STEM
$OutputDirName      = 'dist'                    # config.rs: BUILD_OUTPUT_DIR_NAME
$PageRelativePath   = 'web/index.html'          # config.rs: INDEX_PAGE_RELATIVE_PATH
$LogPrefix          = '[chiron-web]'            # config.rs: LOG_PREFIX
$WasmBindgenVersion = '0.2.130'                 # 与 Cargo.lock 里的 wasm-bindgen 版本对齐
$EnableWebThreads   = $false                    # 固定 false：不启用 gpui-kit 的 web-threads

# ---------------------------------------------------------------------------
# 由上面的变量推导出的路径（脚本正文只用这些名字）
# ---------------------------------------------------------------------------
$CrateDir        = Split-Path -Parent $PSScriptRoot
$WorkspaceDir    = (Resolve-Path (Join-Path $CrateDir '..\..')).Path
$WorkspaceToml   = Join-Path $WorkspaceDir 'Cargo.toml'
$OutputDir       = Join-Path $CrateDir $OutputDirName
$PagePath        = (Resolve-Path (Join-Path $CrateDir $PageRelativePath)).Path
$OutputPagePath  = Join-Path $OutputDir (Split-Path -Leaf $PageRelativePath)
$TargetDir       = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $WorkspaceDir 'target' }
$CargoProfileDir = if ($BuildProfile -eq 'release') { 'release' } else { 'debug' }
$ProfileArgs     = if ($BuildProfile -eq 'release') { @('--release') } else { @() }
$WasmOutputDir = Join-Path (Join-Path $TargetDir $WasmTarget) $CargoProfileDir
$WasmInput     = Join-Path $WasmOutputDir "$WasmArtifactStem.wasm"

function Write-Log([string]$Message) {
    Write-Host "$LogPrefix $Message"
}

if ($EnableWebThreads) {
    throw 'web-threads 未启用（本骨架只用稳定工具链 + wasm32-unknown-unknown）。'
}

# --- 1. 构建 wasm 产物 ------------------------------------------------------
Write-Log "cargo build -p $CrateName --target $WasmTarget ($BuildProfile)"
& cargo build --manifest-path $WorkspaceToml -p $CrateName --target $WasmTarget @ProfileArgs --target-dir $TargetDir
if ($LASTEXITCODE -ne 0) {
    throw "cargo build 失败（exit code $LASTEXITCODE）"
}
if (-not (Test-Path -LiteralPath $WasmInput)) {
    throw "未找到 wasm 产物：$WasmInput"
}

# --- 2. 生成浏览器绑定（--target web）--------------------------------------
if (-not (Get-Command 'wasm-bindgen' -ErrorAction SilentlyContinue)) {
    throw "未找到 wasm-bindgen CLI，请先安装：cargo install wasm-bindgen-cli --version $WasmBindgenVersion"
}
New-Item -ItemType Directory -Force -Path $OutputDir | Out-Null
Write-Log "wasm-bindgen --target web -> $OutputDir"
& wasm-bindgen --target web --no-typescript --out-dir $OutputDir --out-name $WasmArtifactStem $WasmInput
if ($LASTEXITCODE -ne 0) {
    throw "wasm-bindgen 失败（exit code $LASTEXITCODE）"
}

# --- 3. 拷贝页面 ------------------------------------------------------------
Copy-Item -LiteralPath $PagePath -Destination $OutputPagePath -Force
Write-Log "index.html -> $OutputPagePath"
Write-Log "完成，输出目录：$OutputDir"
