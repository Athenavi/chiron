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
$cuaDriverSource = Join-Path $repoRoot 'resources\cua-driver'
$cuaVerifier = Join-Path $PSScriptRoot 'verify-release-cua-driver.ps1'
$licenseFiles = @(
    'Apache-2.0.txt',
    'BSD-2-Clause.txt',
    'BSD-3-Clause.txt',
    'cua-driver-MIT.txt',
    'cua-driver-node-runtime-NOTICE.md',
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
foreach ($reference in @(
    'licenses/NSIS-COPYING.txt',
    'licenses/pe-sign-MIT.txt',
    'licenses/cua-driver-MIT.txt',
    'licenses/cua-driver-node-runtime-NOTICE.md'
)) {
    if (-not $noticesText.Contains($reference)) {
        throw "THIRD_PARTY_NOTICES.md does not reference $reference"
    }
}
if (-not (Test-Path -LiteralPath $cuaVerifier -PathType Leaf)) {
    throw "missing cua-driver release verifier: $cuaVerifier"
}
$cuaManifestPath = Join-Path $cuaDriverSource 'manifest.json'
if (-not (Test-Path -LiteralPath $cuaManifestPath -PathType Leaf)) {
    throw 'missing cua-driver input: resources/cua-driver/manifest.json'
}
try {
    $cuaManifest = Get-Content -LiteralPath $cuaManifestPath -Raw | ConvertFrom-Json
} catch {
    throw "invalid cua-driver manifest: $($_.Exception.Message)"
}
if ([int]$cuaManifest.schemaVersion -ne 1 -or $cuaManifest.name -cne 'cua-driver' -or $cuaManifest.platform -cne 'win32-x64') {
    throw 'unsupported cua-driver manifest'
}
$cuaManifestFiles = @($cuaManifest.files)
if ($cuaManifestFiles.Count -eq 0) { throw 'cua-driver manifest lists no files' }
# The stage ships the runtime files plus the manifest, README, MIT license and
# the node-runtime MPL-2.0 notice only. The upstream archive and Sigstore
# evidence stay in the repository and are not duplicated into every installer.
$cuaCopyList = @(
    'manifest.json',
    'README.md',
    [string]$cuaManifest.license.path,
    [string]$cuaManifest.thirdPartyNotices.path
)
foreach ($cuaManifestFile in $cuaManifestFiles) { $cuaCopyList += [string]$cuaManifestFile.path }
$cuaCopyList = @($cuaCopyList | Select-Object -Unique)
foreach ($relative in $cuaCopyList) {
    if ([string]::IsNullOrWhiteSpace($relative) -or $relative -match '(^|[\\/])\.\.([\\/]|$)' -or [IO.Path]::IsPathRooted($relative)) {
        throw "unsafe cua-driver manifest path: $relative"
    }
    if (-not (Test-Path -LiteralPath (Join-Path $cuaDriverSource ($relative -replace '/', '\')) -PathType Leaf)) {
        throw "missing cua-driver input: resources/cua-driver/$relative"
    }
}
# The licenses/ copies listed in THIRD_PARTY_NOTICES.md must stay verbatim
# copies of the upstream texts shipped inside the cua-driver resource tree.
foreach ($pair in @(
    @{ License = 'cua-driver-MIT.txt'; Asset = 'LICENSE.md' },
    @{ License = 'cua-driver-node-runtime-NOTICE.md'; Asset = 'upstream\node-runtime-NOTICE.md' }
)) {
    $licenseHash = (Get-FileHash -LiteralPath (Join-Path $licensesSource $pair.License) -Algorithm SHA256).Hash
    $assetHash = (Get-FileHash -LiteralPath (Join-Path $cuaDriverSource $pair.Asset) -Algorithm SHA256).Hash
    if ($licenseHash -ne $assetHash) {
        throw "licenses/$($pair.License) differs from resources/cua-driver/$($pair.Asset)"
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
$cuaStage = Join-Path $stage 'resources\cua-driver'
foreach ($relative in $cuaCopyList) {
    $destination = Join-Path $cuaStage ($relative -replace '/', '\')
    $destinationParent = Split-Path -Parent $destination
    if (-not (Test-Path -LiteralPath $destinationParent -PathType Container)) {
        New-Item -ItemType Directory -Force -Path $destinationParent | Out-Null
    }
    Copy-Item -LiteralPath (Join-Path $cuaDriverSource ($relative -replace '/', '\')) -Destination $destination -Force
}
# Re-read the manifest and every staged file: sizes and SHA-256 must match, the
# runtime file set must be exact, and cua-driver.exe --version must answer
# without starting any driver service.
& $cuaVerifier -Root $cuaStage -ExactTree
$cuaStagedBytes = [long]((Get-ChildItem -LiteralPath $cuaStage -Recurse -File | Measure-Object -Property Length -Sum).Sum)
Write-Host "staged cua-driver resources: $cuaStage ($cuaStagedBytes bytes)"
if ($Version) {
    $desktop = Join-Path $stage 'chiron-desktop.exe'
    $reported = (& $desktop --version | Out-String).Trim()
    if ($LASTEXITCODE -ne 0) { throw "chiron-desktop --version failed (exit $LASTEXITCODE)" }
    if ($reported -ne "Chiron $Version") {
        throw "chiron-desktop reports '$reported', expected 'Chiron $Version'"
    }
}
Write-Host "staged release tree: $stage"
