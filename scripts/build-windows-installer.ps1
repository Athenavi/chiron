<#
.SYNOPSIS
    Build the per-user Windows NSIS installer from a staged release tree.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$StageDir,
    [Parameter(Mandatory = $true)][string]$Version,
    [Parameter(Mandatory = $true)][string]$OutFile,
    [string]$NsiScript,
    [string]$Makensis
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$repoRoot = Split-Path -Parent $PSScriptRoot
if (-not $NsiScript) { $NsiScript = Join-Path $repoRoot 'deploy\windows\chiron-installer.nsi' }
$NsiScript = [IO.Path]::GetFullPath($NsiScript)
$stageFull = [IO.Path]::GetFullPath($StageDir)
$outFull = [IO.Path]::GetFullPath($OutFile)
if (-not (Test-Path -LiteralPath $NsiScript -PathType Leaf)) { throw "NSIS script not found: $NsiScript" }
if (-not (Test-Path -LiteralPath $stageFull -PathType Container)) { throw "stage dir not found: $stageFull" }
foreach ($required in @(
    'chiron-desktop.exe',
    'chiron-updater.exe',
    'LICENSE',
    'THIRD_PARTY_NOTICES.md',
    'licenses\Apache-2.0.txt',
    'licenses\BSD-2-Clause.txt',
    'licenses\BSD-3-Clause.txt',
    'licenses\cua-driver-MIT.txt',
    'licenses\cua-driver-node-runtime-NOTICE.md',
    'licenses\LGPL-3.0.txt',
    'licenses\MIT.txt',
    'licenses\MPL-2.0.txt',
    'licenses\NSIS-COPYING.txt',
    'licenses\PostgreSQL.txt',
    'licenses\README.md',
    'licenses\overrides.json',
    'licenses\pe-sign-MIT.txt',
    'resources\cua-driver\manifest.json',
    'resources\cua-driver\README.md',
    'resources\cua-driver\LICENSE.md',
    'resources\cua-driver\upstream\node-runtime-NOTICE.md',
    'resources\cua-driver\win32-x64\cua-cursor-theme.exe',
    'resources\cua-driver\win32-x64\cua-driver-uia.exe',
    'resources\cua-driver\win32-x64\cua-driver.exe',
    'resources\cua-driver\win32-x64\cua_driver_abi.h',
    'resources\cua-driver\win32-x64\cua_driver_node_runtime.node',
    'resources\cua-driver\win32-x64\cua_driver_sdk.dll',
    'chiron-release-codesign.cer'
)) {
    $candidate = Join-Path $stageFull $required
    if (-not (Test-Path -LiteralPath $candidate -PathType Leaf)) { throw "stage is missing $required" }
}

# Re-check the complete cua-driver tree before NSIS embeds it. The installer's
# File /r directive copies this directory verbatim, so the exact-tree check also
# guarantees no upstream archive or other uncounted file is packed.
$cuaVerifier = Join-Path $PSScriptRoot 'verify-release-cua-driver.ps1'
if (-not (Test-Path -LiteralPath $cuaVerifier -PathType Leaf)) { throw "cua-driver release verifier not found: $cuaVerifier" }
$cuaStage = Join-Path $stageFull 'resources\cua-driver'
& $cuaVerifier -Root $cuaStage -ExactTree
foreach ($pair in @(
    @{ License = 'licenses\cua-driver-MIT.txt'; Asset = 'resources\cua-driver\LICENSE.md' },
    @{ License = 'licenses\cua-driver-node-runtime-NOTICE.md'; Asset = 'resources\cua-driver\upstream\node-runtime-NOTICE.md' }
)) {
    $licenseHash = (Get-FileHash -LiteralPath (Join-Path $stageFull $pair.License) -Algorithm SHA256).Hash
    $assetHash = (Get-FileHash -LiteralPath (Join-Path $stageFull $pair.Asset) -Algorithm SHA256).Hash
    if ($licenseHash -ne $assetHash) {
        throw "stage $($pair.License) differs from $($pair.Asset)"
    }
}

if ($Version -notmatch '^(\d+)\.(\d{2})(\d{2})(\d{2})\.(\d+)$') {
    throw "version must match major.YYMMDD.seq (for example 2.270101.1): $Version"
}
$major = [int]$Matches[1]
$yy = [int]$Matches[2]
$mmdd = [int]("$($Matches[3])$($Matches[4])")
$seq = [int]$Matches[5]
if ($major -gt 65535 -or $yy -gt 99 -or $mmdd -lt 101 -or $mmdd -gt 1231 -or $seq -lt 1 -or $seq -gt 65535) {
    throw "version cannot be represented as a four-part Windows file version: $Version"
}
$fileVersion = "$major.$yy.$mmdd.$seq"

if ($Makensis) {
    if (-not (Test-Path -LiteralPath $Makensis -PathType Leaf)) { throw "makensis not found: $Makensis" }
    $tool = [IO.Path]::GetFullPath($Makensis)
} else {
    $cmd = Get-Command 'makensis.exe' -ErrorAction SilentlyContinue
    if (-not $cmd) { throw 'makensis.exe not found on PATH.' }
    $tool = $cmd.Source
}

$outParent = Split-Path -Parent $outFull
if ($outParent) { New-Item -ItemType Directory -Force -Path $outParent | Out-Null }
$arguments = @(
    "/DVERSION=$Version",
    "/DFILE_VERSION=$fileVersion",
    "/DSTAGE_DIR=$stageFull",
    "/DOUT_FILE=$outFull",
    $NsiScript
)
$previous = $ErrorActionPreference
$ErrorActionPreference = 'Continue'
try {
    $output = & $tool @arguments 2>&1 | Out-String
    $code = $LASTEXITCODE
} finally {
    $ErrorActionPreference = $previous
}
if ($code -ne 0) {
    throw "makensis failed (exit $code): $($output.Trim())"
}
if (-not (Test-Path -LiteralPath $outFull -PathType Leaf)) {
    throw "makensis reported success but did not produce $outFull"
}
$installerVersion = (Get-Item -LiteralPath $outFull).VersionInfo.FileVersion
if ($installerVersion -ne $Version) {
    throw "installer reports file version '$installerVersion', expected '$Version'"
}
Write-Host "built installer: $outFull (file version $fileVersion)"
