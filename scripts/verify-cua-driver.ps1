[CmdletBinding()]
param(
    [string]$Root,
    [switch]$SkipSignatureCheck
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if ([string]::IsNullOrWhiteSpace($Root)) {
    $Root = Join-Path (Split-Path -Parent $PSScriptRoot) 'resources\cua-driver'
}

# These pins are intentionally duplicated from fetch-cua-driver.ps1. A local
# manifest that has been edited together with its files is not sufficient
# evidence: the archive, upstream evidence, and license must match the
# official release digests recorded here.
$ReleaseVersion = '0.73.7'
$ReleaseTag = 'cua-driver-rs-v0.73.7'
$ReleaseCommit = 'fb3fb6b9a05ac64c9a3775e226814aab2718a0c9'
$ReleasePublishedAt = '2026-12-08T12:17:09Z'
$Repository = 'trycua/cua'
$AssetName = 'cua-driver-rs-0.73.7-windows-x86_64-binary.zip'
$AssetBaseUrl = "https://github.com/$Repository/releases/download/$ReleaseTag"
$ExpectedVersionOutput = 'cua-driver 0.73.7'
$ExpectedSignerOrganization = 'Cua AI, Inc.'

$PinnedEvidence = @(
    [pscustomobject]@{ Path = "upstream/$AssetName"; Url = "$AssetBaseUrl/$AssetName"; Bytes = 33202254L; Sha256 = '6c631eabe1504c613d16567a2df245c441a7f37f11ca7818416e5085f9b2d8c3' }
    [pscustomobject]@{ Path = "upstream/$AssetName.sigstore.json"; Url = "$AssetBaseUrl/$AssetName.sigstore.json"; Bytes = 8733L; Sha256 = 'b78d7ee9702aca599fbaea622eb79d5c32b48cc8fc0a1db769970cdbde6c6b92' }
    [pscustomobject]@{ Path = 'upstream/SHA256SUMS'; Url = "$AssetBaseUrl/SHA256SUMS"; Bytes = 2111L; Sha256 = '442b419c7fa1c020ef4310887b8d944ece9fd255a23a2c6be587e9bffa40aa54' }
    [pscustomobject]@{ Path = 'upstream/SHA256SUMS.sigstore.json'; Url = "$AssetBaseUrl/SHA256SUMS.sigstore.json"; Bytes = 8741L; Sha256 = '6c0b38857655b444c5b9932d1e92c446508195e10b732ea065b272e6d05c44f2' }
    [pscustomobject]@{ Path = 'upstream/release-manifest.json'; Url = "$AssetBaseUrl/release-manifest.json"; Bytes = 8963L; Sha256 = '5c98fa241aaef392215da07ebad9b0936155e38391737a0470c1e2857834562e' }
    [pscustomobject]@{ Path = 'upstream/node-runtime-NOTICE.md'; Url = "https://raw.githubusercontent.com/$Repository/$ReleaseTag/libs/cua-driver/scripts/node-runtime-NOTICE.md"; Bytes = 862L; Sha256 = '6108c4abd38b0c7f1f1323b793a654123c3f049442f9232cbc9cc792107487c1' }
)
$PinnedLicense = [pscustomobject]@{
    Path = 'LICENSE.md'
    Url = "https://raw.githubusercontent.com/$Repository/$ReleaseTag/LICENSE.md"
    Bytes = 1069L
    Sha256 = 'c0779290c1d4783169aa3dbfb55feb505e563ef8a004bbf55298ceffcfbda8d9'
}
$ArchivePin = $PinnedEvidence | Where-Object { $_.Path -eq "upstream/$AssetName" } | Select-Object -First 1

function Get-Sha256Hex {
    param([Parameter(Mandatory = $true)][string]$Path)
    (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash.ToLowerInvariant()
}

function Assert-FileMatches {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][long]$Bytes,
        [Parameter(Mandatory = $true)][string]$Sha256,
        [Parameter(Mandatory = $true)][string]$Label
    )
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "$Label is missing: $Path"
    }
    $actualBytes = (Get-Item -LiteralPath $Path).Length
    if ($actualBytes -ne $Bytes) {
        throw "$Label size mismatch: expected $Bytes, got $actualBytes ($Path)"
    }
    $actualSha = Get-Sha256Hex -Path $Path
    if ($actualSha -cne $Sha256) {
        throw "$Label SHA-256 mismatch: expected $Sha256, got $actualSha ($Path)"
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
    $stdoutTask = $process.StandardOutput.ReadToEndAsync()
    $stderrTask = $process.StandardError.ReadToEndAsync()
    if (-not $process.WaitForExit(15000)) {
        try { $process.Kill() } catch { }
        $process.Dispose()
        throw 'cua-driver.exe --version timed out after 15 seconds.'
    }
    $stdout = $stdoutTask.GetAwaiter().GetResult()
    $stderr = $stderrTask.GetAwaiter().GetResult()
    $exitCode = $process.ExitCode
    $process.Dispose()
    if ($exitCode -ne 0) {
        throw "cua-driver.exe --version exited with $exitCode. stderr: $($stderr.Trim())"
    }
    $stdout.Trim().TrimStart([char]0xFEFF)
}

function Get-ZipEntriesInfo {
    param([Parameter(Mandatory = $true)][string]$ArchivePath)

    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [System.IO.Compression.ZipFile]::OpenRead($ArchivePath)
    try {
        foreach ($entry in $zip.Entries) {
            if ($entry.FullName -cnotmatch '^[A-Za-z0-9._-]+$') {
                throw "Archive contains an unexpected or unsafe entry: $($entry.FullName)"
            }
            $stream = $entry.Open()
            $sha = [System.Security.Cryptography.SHA256]::Create()
            try {
                $hashBytes = $sha.ComputeHash($stream)
                $hashHex = ([System.BitConverter]::ToString($hashBytes)).Replace('-', '').ToLowerInvariant()
            }
            finally {
                $sha.Dispose()
                $stream.Dispose()
            }
            [pscustomobject]@{ Name = $entry.FullName; Bytes = [long]$entry.Length; Sha256 = $hashHex }
        }
    }
    finally {
        $zip.Dispose()
    }
}

try {
    Write-Host "[1/7] Checking manifest and license..."
    $manifestPath = Join-Path $Root 'manifest.json'
    if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) { throw "Manifest not found: $manifestPath" }
    $manifest = Get-Content -Raw -LiteralPath $manifestPath | ConvertFrom-Json

    if ([int]$manifest.schemaVersion -ne 1) { throw 'Unsupported manifest schemaVersion.' }
    if ($manifest.name -cne 'cua-driver') { throw 'Manifest name is not cua-driver.' }
    if ($manifest.version -cne $ReleaseVersion) { throw "Manifest version is not $ReleaseVersion." }
    if ($manifest.platform -cne 'win32-x64') { throw 'Manifest platform is not win32-x64.' }
    if ($manifest.versionCommand -cne 'win32-x64/cua-driver.exe --version') { throw 'Manifest versionCommand is unexpected.' }
    if ($manifest.versionOutput -cne $ExpectedVersionOutput) { throw 'Manifest versionOutput does not match the pinned version.' }
    if ($manifest.source.type -cne 'github-release-asset') { throw 'Manifest source.type is not github-release-asset.' }
    if ($manifest.source.repository -cne $Repository) { throw 'Manifest source.repository is not trycua/cua.' }
    if ($manifest.source.releaseTag -cne $ReleaseTag) { throw 'Manifest source.releaseTag does not match the pinned tag.' }
    if ($manifest.source.commit -cne $ReleaseCommit) { throw 'Manifest source.commit does not match the pinned commit.' }
    if ($manifest.source.releasePublishedAt -cne $ReleasePublishedAt) { throw 'Manifest releasePublishedAt does not match the pinned release.' }
    if ($manifest.source.assetName -cne $AssetName) { throw 'Manifest source.assetName does not match the pinned asset.' }
    if ($manifest.source.assetUrl -cne "$AssetBaseUrl/$AssetName") { throw 'Manifest source.assetUrl does not match the pinned asset URL.' }
    if ($manifest.source.archive.path -cne $ArchivePin.Path -or [long]$manifest.source.archive.bytes -ne $ArchivePin.Bytes -or $manifest.source.archive.sha256 -cne $ArchivePin.Sha256) {
        throw 'Manifest source.archive does not match the pinned upstream archive.'
    }

    if ($manifest.license.spdx -cne 'MIT' -or $manifest.license.path -cne $PinnedLicense.Path -or
        $manifest.license.url -cne $PinnedLicense.Url -or [long]$manifest.license.bytes -ne $PinnedLicense.Bytes -or
        $manifest.license.sha256 -cne $PinnedLicense.Sha256) {
        throw 'Manifest license does not match the pinned MIT license.'
    }
    Assert-FileMatches -Path (Join-Path $Root $PinnedLicense.Path) -Bytes $PinnedLicense.Bytes -Sha256 $PinnedLicense.Sha256 -Label $PinnedLicense.Path
    $licenseText = Get-Content -Raw -LiteralPath (Join-Path $Root $PinnedLicense.Path)
    if ($licenseText -notmatch '(?m)^MIT License\s*$') { throw 'LICENSE.md does not contain the MIT License text.' }

    $notice = $manifest.thirdPartyNotices
    $noticePin = $PinnedEvidence | Where-Object { $_.Path -eq 'upstream/node-runtime-NOTICE.md' } | Select-Object -First 1
    if ($notice.path -cne $noticePin.Path -or $notice.component -cne 'win32-x64/cua_driver_node_runtime.node' -or
        $notice.spdx -cne 'MPL-2.0' -or $notice.url -cne $noticePin.Url -or $notice.sha256 -cne $noticePin.Sha256) {
        throw 'Manifest thirdPartyNotices does not match the pinned MPL-2.0 notice.'
    }
    Assert-FileMatches -Path (Join-Path $Root $noticePin.Path) -Bytes $noticePin.Bytes -Sha256 $noticePin.Sha256 -Label $noticePin.Path

    $manifestEvidence = @($manifest.evidence)
    if ($manifestEvidence.Count -ne $PinnedEvidence.Count) { throw 'Manifest evidence list has an unexpected number of entries.' }
    foreach ($pin in $PinnedEvidence) {
        $found = @($manifestEvidence | Where-Object { $_.path -ceq $pin.Path })
        if ($found.Count -ne 1) { throw "Manifest evidence must contain exactly one entry for $($pin.Path)." }
        if ([long]$found[0].bytes -ne $pin.Bytes -or $found[0].sha256 -cne $pin.Sha256 -or $found[0].url -cne $pin.Url) {
            throw "Manifest evidence does not match the pinned values for $($pin.Path)."
        }
    }

    $manifestFiles = @($manifest.files)
    if ($manifestFiles.Count -eq 0) { throw 'Manifest files list is empty.' }
    $seen = @{}
    foreach ($file in $manifestFiles) {
        if ($file.path -cnotmatch '^win32-x64/[A-Za-z0-9._-]+$') { throw "Unsafe or unsupported manifest file path: $($file.path)" }
        if ($seen.ContainsKey($file.path)) { throw "Duplicate manifest file path: $($file.path)" }
        $seen[$file.path] = $true
        if ($file.sha256 -cnotmatch '^[0-9a-f]{64}$') { throw "Invalid SHA-256 in manifest for $($file.path)." }
        if ([long]$file.bytes -lt 0) { throw "Invalid byte count in manifest for $($file.path)." }
    }

    Write-Host "[2/7] Checking upstream evidence..."
    foreach ($pin in $PinnedEvidence) {
        Assert-FileMatches -Path (Join-Path $Root $pin.Path) -Bytes $pin.Bytes -Sha256 $pin.Sha256 -Label $pin.Path
    }
    $sumsPath = Join-Path $Root 'upstream/SHA256SUMS'
    $matchingSums = @()
    foreach ($line in Get-Content -LiteralPath $sumsPath) {
        if ($line -match '^([0-9a-fA-F]{64})\s+\*?(.+?)\s*$' -and $Matches[2] -ceq $AssetName) {
            $matchingSums += $Matches[1].ToLowerInvariant()
        }
    }
    if ($matchingSums.Count -ne 1 -or $matchingSums[0] -cne $ArchivePin.Sha256) {
        throw 'SHA256SUMS does not contain exactly the pinned digest for the Windows x64 asset.'
    }
    $releaseManifest = Get-Content -Raw -LiteralPath (Join-Path $Root 'upstream/release-manifest.json') | ConvertFrom-Json
    if ($releaseManifest.version -cne $ReleaseVersion -or $releaseManifest.tag -cne $ReleaseTag -or $releaseManifest.sha -cne $ReleaseCommit) {
        throw 'release-manifest.json does not match the pinned version, tag, and commit.'
    }
    $releaseAssets = @($releaseManifest.assets | Where-Object { $_.name -ceq $AssetName })
    if ($releaseAssets.Count -ne 1 -or $releaseAssets[0].sha256 -cne $ArchivePin.Sha256 -or [long]$releaseAssets[0].bytes -ne $ArchivePin.Bytes) {
        throw 'release-manifest.json does not match the pinned Windows x64 archive digest and size.'
    }

    Write-Host "[3/7] Checking runtime files..."
    $runtimeDir = Join-Path $Root 'win32-x64'
    if (-not (Test-Path -LiteralPath $runtimeDir -PathType Container)) { throw "Runtime directory not found: $runtimeDir" }
    $presentFiles = @()
    foreach ($item in Get-ChildItem -Force -LiteralPath $runtimeDir) {
        if ($item.PSIsContainer) { throw "Unexpected directory in runtime folder: $($item.Name)" }
        $presentFiles += $item.Name
    }
    $expectedRuntimeNames = @($manifestFiles | ForEach-Object { $_.path.Substring('win32-x64/'.Length) })
    if (@($expectedRuntimeNames | Select-Object -Unique).Count -ne $expectedRuntimeNames.Count) { throw 'Duplicate filenames in manifest.' }
    $unexpected = @($presentFiles | Where-Object { $expectedRuntimeNames -cnotcontains $_ })
    $missing = @($expectedRuntimeNames | Where-Object { $presentFiles -cnotcontains $_ })
    if ($unexpected.Count -gt 0 -or $missing.Count -gt 0) {
        throw "Runtime file set mismatch. Unexpected: $($unexpected -join ', '); missing: $($missing -join ', ')"
    }
    foreach ($file in $manifestFiles) {
        Assert-FileMatches -Path (Join-Path $Root ($file.path -replace '/', '\')) -Bytes ([long]$file.bytes) -Sha256 $file.sha256 -Label $file.path
    }

    Write-Host "[4/7] Checking installed files against the original archive..."
    $archivePath = Join-Path $Root ($ArchivePin.Path -replace '/', '\')
    $zipEntries = @(Get-ZipEntriesInfo -ArchivePath $archivePath)
    $zipEntryNames = @($zipEntries | ForEach-Object { $_.Name } | Sort-Object)
    if ($zipEntryNames.Count -ne $expectedRuntimeNames.Count -or @($zipEntryNames | Select-Object -Unique).Count -ne $zipEntryNames.Count) {
        throw 'Archive entries do not match the expected set of runtime files.'
    }
    if (($zipEntryNames -join "`n") -cne (@($expectedRuntimeNames | Sort-Object) -join "`n")) {
        throw 'Archive entries do not exactly match manifest runtime files.'
    }
    foreach ($entryInfo in $zipEntries) {
        $expectedPath = "win32-x64/$($entryInfo.Name)"
        $manifestFile = @($manifestFiles | Where-Object { $_.path -ceq $expectedPath })
        if ($manifestFile.Count -ne 1) { throw "Archive entry $($entryInfo.Name) is not uniquely listed in the manifest." }
        if ($entryInfo.Bytes -ne [long]$manifestFile[0].bytes -or $entryInfo.Sha256 -cne $manifestFile[0].sha256) {
            throw "Installed file $expectedPath does not match the original archive entry."
        }
    }

    Write-Host "[5/7] Checking cua-driver.exe --version..."
    $versionOutput = Get-VersionOutput -ExePath (Join-Path $runtimeDir 'cua-driver.exe')
    if ($versionOutput -cne $ExpectedVersionOutput) {
        throw "Unexpected version output: '$versionOutput' (expected '$ExpectedVersionOutput')."
    }
    Write-Host "      version: $versionOutput"

    Write-Host "[6/7] Checking Authenticode signatures..."
    if ($SkipSignatureCheck.IsPresent) {
        Write-Host '      skipped by -SkipSignatureCheck'
    }
    else {
        $signedFiles = @($manifestFiles | Where-Object { $_.path -match '\.(exe|dll|node)$' })
        if ($signedFiles.Count -eq 0) { throw 'No PE files found for signature checking.' }
        foreach ($file in $signedFiles) {
            $filePath = Join-Path $Root ($file.path -replace '/', '\')
            $signature = Get-AuthenticodeSignature -LiteralPath $filePath
            if ($signature.Status -ne 'Valid') {
                throw "Authenticode signature is not valid for $($file.path): $($signature.Status)"
            }
            $subject = $signature.SignerCertificate.Subject
            if ($subject -notlike "*CN=`"$ExpectedSignerOrganization`"*" -or $subject -notlike "*O=`"$ExpectedSignerOrganization`"*") {
                throw "Unexpected Authenticode signer for $($file.path): $subject"
            }
        }
        Write-Host "      signed by $ExpectedSignerOrganization (valid)"
    }

    Write-Host "[7/7] PASS: cua-driver $ReleaseVersion win32-x64; manifest, files, archive, version, and evidence verified."
    exit 0
}
catch {
    [Console]::Error.WriteLine("cua-driver verify failed: " + $_.Exception.Message)
    exit 1
}
