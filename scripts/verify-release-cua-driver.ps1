<#
.SYNOPSIS
    Verify the cua-driver asset tree that is copied into a Windows release stage.
.DESCRIPTION
    The release stage ships resources/cua-driver without the upstream archive and
    Sigstore evidence. This script validates that tree against its manifest:
    manifest identity, the exact win32-x64 file set, byte sizes and SHA-256 digests,
    LICENSE.md, the node-runtime MPL-2.0 notice, README.md, and the version reported
    by cua-driver.exe --version.

    scripts/verify-cua-driver.ps1 remains the source-of-truth check for the full
    repository asset directory (including upstream evidence and Authenticode).
    This script deliberately does not need the upstream archive.

    Failures are thrown, so a caller stops and powershell.exe -File returns a
    non-zero exit code.
.PARAMETER Root
    Directory that contains manifest.json and win32-x64 (staged as
    resources/cua-driver).
.PARAMETER ExactTree
    Require that only the files copied by scripts/stage-windows-release.ps1 are
    present. Use this for release stages and installers; leave it off for the full
    repository resource directory, which also holds upstream evidence.
.PARAMETER SkipVersionCheck
    Skip running cua-driver.exe --version. Hash and license checks still run.
.PARAMETER CheckSignature
    Also require valid Authenticode signatures from Cua AI, Inc. on the PE files.
    The release gate relies on the pinned SHA-256 manifest by default.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Root,
    [switch]$ExactTree,
    [switch]$SkipVersionCheck,
    [switch]$CheckSignature
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Get-Sha256Hex {
    param([Parameter(Mandatory = $true)][string]$Path)
    (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Assert-ManifestFile {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Label,
        [Parameter(Mandatory = $true)][long]$Bytes,
        [Parameter(Mandatory = $true)][string]$Sha256
    )
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "cua-driver file missing: $Label"
    }
    $actualBytes = [long](Get-Item -LiteralPath $Path).Length
    if ($actualBytes -ne $Bytes) {
        throw "cua-driver size mismatch for ${Label}: expected $Bytes, got $actualBytes"
    }
    $actualSha = Get-Sha256Hex -Path $Path
    if ($actualSha -cne $Sha256.ToLowerInvariant()) {
        throw "cua-driver SHA-256 mismatch for ${Label}: expected $($Sha256.ToLowerInvariant()), got $actualSha"
    }
}

function Get-VersionOutput {
    param([Parameter(Mandatory = $true)][string]$ExePath)

    $startInfo = New-Object System.Diagnostics.ProcessStartInfo
    $startInfo.FileName = $ExePath
    $startInfo.Arguments = '--version'
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    $process = New-Object System.Diagnostics.Process
    $process.StartInfo = $startInfo
    if (-not $process.Start()) { throw 'Could not start cua-driver.exe --version.' }
    try {
        $stdoutTask = $process.StandardOutput.ReadToEndAsync()
        $stderrTask = $process.StandardError.ReadToEndAsync()
        if (-not $process.WaitForExit(15000)) {
            try { $process.Kill() } catch { }
            throw 'cua-driver.exe --version timed out after 15 seconds.'
        }
        $stdout = $stdoutTask.GetAwaiter().GetResult()
        $stderr = $stderrTask.GetAwaiter().GetResult()
        $exitCode = $process.ExitCode
    } finally {
        $process.Dispose()
    }
    if ($exitCode -ne 0) {
        throw "cua-driver.exe --version exited with $exitCode. stderr: $($stderr.Trim())"
    }
    $stdout.Trim().TrimStart([char]0xFEFF)
}

if ([string]::IsNullOrWhiteSpace($Root)) { throw 'cua-driver root directory is required.' }
$rootFull = [IO.Path]::GetFullPath($Root)
if (-not (Test-Path -LiteralPath $rootFull -PathType Container)) {
    throw "cua-driver root not found: $rootFull"
}

$manifestPath = Join-Path $rootFull 'manifest.json'
if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) {
    throw "cua-driver manifest missing: $manifestPath"
}
try {
    $manifest = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json
} catch {
    throw "cua-driver manifest is not valid JSON: $($_.Exception.Message)"
}
if ([int]$manifest.schemaVersion -ne 1) { throw 'unsupported cua-driver manifest schemaVersion.' }
if ($manifest.name -cne 'cua-driver') { throw 'cua-driver manifest name mismatch.' }
if ($manifest.platform -cne 'win32-x64') { throw 'cua-driver manifest platform mismatch.' }
if ([string]::IsNullOrWhiteSpace([string]$manifest.version)) { throw 'cua-driver manifest version is empty.' }
if ($manifest.versionCommand -cne 'win32-x64/cua-driver.exe --version') {
    throw 'cua-driver manifest versionCommand is unexpected.'
}
if ([string]::IsNullOrWhiteSpace([string]$manifest.versionOutput)) {
    throw 'cua-driver manifest versionOutput is empty.'
}

$licenseRelative = [string]$manifest.license.path
if ($licenseRelative -cne 'LICENSE.md') { throw "unexpected cua-driver license path: $licenseRelative" }
if ([string]$manifest.license.spdx -cne 'MIT') { throw 'cua-driver license must be MIT.' }
Assert-ManifestFile -Path (Join-Path $rootFull 'LICENSE.md') -Label 'LICENSE.md' `
    -Bytes ([long]$manifest.license.bytes) -Sha256 ([string]$manifest.license.sha256)
$licenseText = Get-Content -LiteralPath (Join-Path $rootFull 'LICENSE.md') -Raw
if ($licenseText -notmatch '(?m)^MIT License\s*$') {
    throw 'cua-driver LICENSE.md does not contain the MIT License text.'
}

$noticeRelative = [string]$manifest.thirdPartyNotices.path
if ($noticeRelative -cne 'upstream/node-runtime-NOTICE.md') {
    throw "unexpected cua-driver node-runtime notice path: $noticeRelative"
}
if ([string]$manifest.thirdPartyNotices.spdx -cne 'MPL-2.0') {
    throw 'cua-driver node-runtime notice must declare MPL-2.0.'
}
if ([string]$manifest.thirdPartyNotices.component -cne 'win32-x64/cua_driver_node_runtime.node') {
    throw 'cua-driver node-runtime notice names an unexpected component.'
}
$noticePath = Join-Path $rootFull ($noticeRelative -replace '/', '\')
if (-not (Test-Path -LiteralPath $noticePath -PathType Leaf)) {
    throw "cua-driver node-runtime notice missing: $noticeRelative"
}
if ((Get-Item -LiteralPath $noticePath).Length -le 0) {
    throw "cua-driver node-runtime notice is empty: $noticeRelative"
}
$noticeSha = [string]$manifest.thirdPartyNotices.sha256
if ((Get-Sha256Hex -Path $noticePath) -cne $noticeSha.ToLowerInvariant()) {
    throw "cua-driver SHA-256 mismatch for $noticeRelative"
}
$noticeText = Get-Content -LiteralPath $noticePath -Raw
if ($noticeText -notmatch 'Mozilla Public License 2\.0') {
    throw 'cua-driver node-runtime notice does not mention the Mozilla Public License 2.0.'
}

$readmePath = Join-Path $rootFull 'README.md'
if (-not (Test-Path -LiteralPath $readmePath -PathType Leaf)) {
    throw 'cua-driver README.md is missing.'
}
if ((Get-Item -LiteralPath $readmePath).Length -le 0) {
    throw 'cua-driver README.md is empty.'
}

$manifestFiles = @($manifest.files)
if ($manifestFiles.Count -eq 0) { throw 'cua-driver manifest lists no files.' }
$seen = @{}
foreach ($file in $manifestFiles) {
    $relative = [string]$file.path
    if ($relative -cnotmatch '^win32-x64/[A-Za-z0-9._-]+$') {
        throw "unsafe or unsupported cua-driver manifest path: $relative"
    }
    if ($seen.ContainsKey($relative)) { throw "duplicate cua-driver manifest path: $relative" }
    $seen[$relative] = $true
    if ([string]$file.sha256 -cnotmatch '^[0-9a-f]{64}$') {
        throw "invalid SHA-256 in manifest for $relative"
    }
    if ([long]$file.bytes -le 0) { throw "invalid byte count in manifest for $relative" }
    Assert-ManifestFile -Path (Join-Path $rootFull ($relative -replace '/', '\')) -Label $relative `
        -Bytes ([long]$file.bytes) -Sha256 ([string]$file.sha256)
}

$runtimeDir = Join-Path $rootFull 'win32-x64'
if (-not (Test-Path -LiteralPath $runtimeDir -PathType Container)) {
    throw "cua-driver runtime directory missing: $runtimeDir"
}
$presentNames = @()
foreach ($item in @(Get-ChildItem -LiteralPath $runtimeDir -Force)) {
    if ($item.PSIsContainer) {
        throw "unexpected directory in cua-driver win32-x64: $($item.Name)"
    }
    $presentNames += $item.Name
}
$expectedNames = @($manifestFiles | ForEach-Object { ([string]$_.path).Substring('win32-x64/'.Length) })
$missing = @($expectedNames | Where-Object { $presentNames -cnotcontains $_ })
$unexpected = @($presentNames | Where-Object { $expectedNames -cnotcontains $_ })
if ($missing.Count -gt 0 -or $unexpected.Count -gt 0) {
    throw "cua-driver runtime file set mismatch. Missing: $($missing -join ', '); unexpected: $($unexpected -join ', ')"
}

if ($ExactTree.IsPresent) {
    $allowedFiles = @{}
    $fileList = @('manifest.json', 'README.md', 'LICENSE.md', $noticeRelative)
    foreach ($file in $manifestFiles) { $fileList += [string]$file.path }
    foreach ($relative in $fileList) { $allowedFiles[$relative.ToLowerInvariant()] = $true }
    $allowedDirs = @{}
    foreach ($relative in $allowedFiles.Keys) {
        $parent = $relative
        while ($parent.Contains('/')) {
            $parent = $parent.Substring(0, $parent.LastIndexOf('/'))
            $allowedDirs[$parent] = $true
        }
    }
    foreach ($item in @(Get-ChildItem -LiteralPath $rootFull -Recurse -Force)) {
        $relative = $item.FullName.Substring($rootFull.Length).TrimStart([char[]]@('\', '/'))
        $key = $relative.Replace('\', '/').ToLowerInvariant()
        if ($item.PSIsContainer) {
            if (-not $allowedDirs.ContainsKey($key)) {
                throw "unexpected directory in cua-driver release tree: $relative"
            }
        } elseif (-not $allowedFiles.ContainsKey($key)) {
            throw "unexpected file in cua-driver release tree: $relative"
        }
    }
}

if (-not $SkipVersionCheck.IsPresent) {
    $reported = Get-VersionOutput -ExePath (Join-Path $runtimeDir 'cua-driver.exe')
    if ($reported -cne [string]$manifest.versionOutput) {
        throw "cua-driver --version reports '$reported', expected '$($manifest.versionOutput)'"
    }
    Write-Host "cua-driver version: $reported"
}

if ($CheckSignature.IsPresent) {
    $expectedSigner = 'Cua AI, Inc.'
    $signedFiles = @($manifestFiles | Where-Object { ([string]$_.path) -match '\.(exe|dll|node)$' })
    if ($signedFiles.Count -eq 0) { throw 'cua-driver manifest lists no PE files to check signatures for.' }
    foreach ($file in $signedFiles) {
        $path = Join-Path $rootFull (([string]$file.path) -replace '/', '\')
        $signature = Get-AuthenticodeSignature -LiteralPath $path
        if ($signature.Status -ne 'Valid') {
            throw "cua-driver Authenticode signature is not valid for $($file.path): $($signature.Status)"
        }
        $subject = $signature.SignerCertificate.Subject
        if ($subject -notlike "*CN=`"$expectedSigner`"*" -or $subject -notlike "*O=`"$expectedSigner`"*") {
            throw "unexpected cua-driver signer for $($file.path): $subject"
        }
    }
    Write-Host "cua-driver PE signatures valid (signer: $expectedSigner)"
}

$totalBytes = [long](($manifestFiles | Measure-Object -Property bytes -Sum).Sum)
Write-Host ("cua-driver release payload verified: {0} {1} ({2} runtime files, {3} bytes)" -f `
    $manifest.name, $manifest.version, $manifestFiles.Count, $totalBytes)
