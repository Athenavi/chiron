#requires -Version 5.1
<#
.SYNOPSIS
    Build chiron-web as WebAssembly (dist/: wasm + JS bindings + index.html).

.DESCRIPTION
    All names and paths are defined in the configuration block below; the script
    body contains no magic paths. Do not enable the gpui-kit web-threads feature
    and do not require nightly / -Z build-std: the target stays
    wasm32-unknown-unknown on the stable toolchain.

    This script is intentionally ASCII-only. Windows PowerShell 5.1 decodes
    BOM-less scripts with the system ANSI code page, so non-ASCII characters in
    comments or strings would break parsing; the repository also forbids a UTF-8
    BOM (scripts/check_source_encoding.py).

.EXAMPLE
    # Windows PowerShell 5.1 or PowerShell 7+
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts/build-wasm.ps1 -BuildProfile dev
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts/build-wasm.ps1 -BuildProfile release

.NOTES
    Cargo artifacts go to the target directory (default rust/target, override
    with CARGO_TARGET_DIR). wasm-bindgen then writes the JS bindings, wasm and
    page to this crate's dist/ directory.
#>
[CmdletBinding()]
param(
    [ValidateSet('dev', 'release')]
    [string]$BuildProfile = 'release'
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# ---------------------------------------------------------------------------
# Central configuration: change values here, never inline paths/names below.
# Each value mirrors a constant in src/config.rs (or web/index.html); keep
# all three in sync.
# ---------------------------------------------------------------------------
$CrateName          = 'chiron-web'              # config.rs: crate form of APP_NAME
$WasmTarget         = 'wasm32-unknown-unknown'  # config.rs: WASM_TARGET
$WasmArtifactStem   = 'chiron_web'              # config.rs: WASM_ARTIFACT_STEM
$OutputDirName      = 'dist'                    # config.rs: BUILD_OUTPUT_DIR_NAME
$PageRelativePath   = 'web/index.html'          # config.rs: INDEX_PAGE_RELATIVE_PATH
$LogPrefix          = '[chiron-web]'            # config.rs: LOG_PREFIX
$WasmBindgenVersion = '0.2.130'                 # matches wasm-bindgen in Cargo.lock
$EnableWebThreads   = $false                    # fixed false: no gpui-kit web-threads

# ---------------------------------------------------------------------------
# Paths derived from the values above.
# ---------------------------------------------------------------------------
$CrateDir        = Split-Path -Parent $PSScriptRoot
$WorkspaceDir    = (Resolve-Path (Join-Path $CrateDir '..\..')).Path
$WorkspaceToml   = Join-Path $WorkspaceDir 'Cargo.toml'
$OutputDir       = Join-Path $CrateDir $OutputDirName
$PagePath        = (Resolve-Path (Join-Path $CrateDir $PageRelativePath)).Path
$OutputPagePath  = Join-Path $OutputDir (Split-Path -Leaf $PageRelativePath)
$TargetDir       = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $WorkspaceDir 'target' }
$CargoProfileDir = if ($BuildProfile -eq 'release') { 'release' } else { 'debug' }
# Keep the array type: an `if` expression unrolls a one-element array into a
# scalar string, and `@ProfileArgs` would then splat the characters of
# "--release" into separate arguments under Windows PowerShell 5.1.
[string[]]$ProfileArgs = if ($BuildProfile -eq 'release') { @('--release') } else { @() }
$WasmOutputDir = Join-Path (Join-Path $TargetDir $WasmTarget) $CargoProfileDir
$WasmInput     = Join-Path $WasmOutputDir "$WasmArtifactStem.wasm"

function Write-Log([string]$Message) {
    Write-Host "$LogPrefix $Message"
}

if ($EnableWebThreads) {
    throw 'web-threads is not enabled (chiron-web uses stable toolchain + wasm32-unknown-unknown only).'
}

# --- 1. Build the wasm artifact ---------------------------------------------
Write-Log "cargo build -p $CrateName --target $WasmTarget ($BuildProfile)"
& cargo build --manifest-path $WorkspaceToml -p $CrateName --target $WasmTarget @ProfileArgs --target-dir $TargetDir
if ($LASTEXITCODE -ne 0) {
    throw "cargo build failed (exit code $LASTEXITCODE)"
}
if (-not (Test-Path -LiteralPath $WasmInput)) {
    throw "wasm artifact not found: $WasmInput"
}

# --- 2. Generate browser bindings (--target web) ----------------------------
if (-not (Get-Command 'wasm-bindgen' -ErrorAction SilentlyContinue)) {
    throw "wasm-bindgen CLI not found. Install it with: cargo install wasm-bindgen-cli --version $WasmBindgenVersion"
}
New-Item -ItemType Directory -Force -Path $OutputDir | Out-Null
Write-Log "wasm-bindgen --target web -> $OutputDir"
& wasm-bindgen --target web --no-typescript --out-dir $OutputDir --out-name $WasmArtifactStem $WasmInput
if ($LASTEXITCODE -ne 0) {
    throw "wasm-bindgen failed (exit code $LASTEXITCODE)"
}

# --- 3. Copy the page -------------------------------------------------------
Copy-Item -LiteralPath $PagePath -Destination $OutputPagePath -Force
Write-Log "index.html -> $OutputPagePath"
Write-Log "done, output directory: $OutputDir"
