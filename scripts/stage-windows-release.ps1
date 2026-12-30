<#
.SYNOPSIS
    Copy the built Rust desktop/updater and notices into a clean release stage.
#>
[CmdletBinding()]
param(
    [string]$CargoTargetDir = 'rust\target',
    [string]$StageDir = 'dist\windows\stage',
    [string]$Version
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$repoRoot = Split-Path -Parent $PSScriptRoot
$licensesSource = Join-Path $repoRoot 'licenses'
$licenseFiles = @(
    'Apache-2.0.txt',
    'BSD-2-Clause.txt',
    'BSD-3-Clause.txt',
    'LGPL-3.0.txt',
    'MIT.txt',
    'MPL-2.0.txt',
    'NSIS-COPYING.txt',
    'PostgreSQL.txt',
    'README.md',
    'overrides.json',
    'pe-sign-MIT.txt'
)
foreach ($licenseFile in $licenseFiles) {
    $candidate = Join-Path $licensesSource $licenseFile
    if (-not (Test-Path -LiteralPath $candidate -PathType Leaf)) {
        throw "missing license input: licenses/$licenseFile"
    }
    if ((Get-Item -LiteralPath $candidate).Length -le 0) {
        throw "license input is empty: licenses/$licenseFile"
    }
}
$noticesSource = Join-Path $repoRoot 'THIRD_PARTY_NOTICES.md'
if (-not (Test-Path -LiteralPath $noticesSource -PathType Leaf)) {
    throw 'missing license input: THIRD_PARTY_NOTICES.md'
}
$noticesText = Get-Content -LiteralPath $noticesSource -Raw
foreach ($reference in @('licenses/NSIS-COPYING.txt', 'licenses/pe-sign-MIT.txt')) {
    if (-not $noticesText.Contains($reference)) {
        throw "THIRD_PARTY_NOTICES.md does not reference $reference"
    }
}
function Resolve-RepoPath([string]$value) {
    if ([IO.Path]::IsPathRooted($value)) { return [IO.Path]::GetFullPath($value) }
    return [IO.Path]::GetFullPath((Join-Path $repoRoot $value))
}
$target = Resolve-RepoPath $CargoTargetDir
$stage = Resolve-RepoPath $StageDir
$releaseDir = Join-Path $target 'release'
$sources = @(
    @{ From = (Join-Path $releaseDir 'chiron-desktop.exe'); To = 'chiron-desktop.exe' },
    @{ From = (Join-Path $releaseDir 'chiron-updater.exe'); To = 'chiron-updater.exe' },
    @{ From = (Join-Path $repoRoot 'LICENSE'); To = 'LICENSE' },
    @{ From = (Join-Path $repoRoot 'THIRD_PARTY_NOTICES.md'); To = 'THIRD_PARTY_NOTICES.md' },
    @{ From = (Join-Path $repoRoot 'rust\crates\chiron-update\trust\chiron-release-codesign.cer'); To = 'chiron-release-codesign.cer' }
)
foreach ($source in $sources) {
    if (-not (Test-Path -LiteralPath $source.From -PathType Leaf)) { throw "missing build input: $($source.From)" }
}
if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
New-Item -ItemType Directory -Force -Path $stage | Out-Null
foreach ($source in $sources) {
    Copy-Item -LiteralPath $source.From -Destination (Join-Path $stage $source.To) -Force
}
Copy-Item -LiteralPath $licensesSource -Destination $stage -Recurse -Force
foreach ($requiredFile in @('LICENSE', 'THIRD_PARTY_NOTICES.md')) {
    if (-not (Test-Path -LiteralPath (Join-Path $stage $requiredFile) -PathType Leaf)) {
        throw "staged release file missing: $requiredFile"
    }
}
foreach ($licenseFile in $licenseFiles) {
    $stagedLicense = Join-Path $stage "licenses\$licenseFile"
    if (-not (Test-Path -LiteralPath $stagedLicense -PathType Leaf)) {
        throw "staged license file missing: licenses/$licenseFile"
    }
    $sourceHash = (Get-FileHash -LiteralPath (Join-Path $licensesSource $licenseFile) -Algorithm SHA256).Hash
    $stagedHash = (Get-FileHash -LiteralPath $stagedLicense -Algorithm SHA256).Hash
    if ($sourceHash -ne $stagedHash) {
        throw "staged license file differs from source: licenses/$licenseFile"
    }
}
if ($Version) {
    $desktop = Join-Path $stage 'chiron-desktop.exe'
    $reported = (& $desktop --version | Out-String).Trim()
    if ($LASTEXITCODE -ne 0) { throw "chiron-desktop --version failed (exit $LASTEXITCODE)" }
    if ($reported -ne "Chiron $Version") {
        throw "chiron-desktop reports '$reported', expected 'Chiron $Version'"
    }
}
Write-Host "staged release tree: $stage"
