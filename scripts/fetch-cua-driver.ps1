[CmdletBinding()]
param(
    [string]$Destination,
    [switch]$Force
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
if ([string]::IsNullOrWhiteSpace($Destination)) {
    $Destination = Join-Path (Split-Path -Parent $PSScriptRoot) 'resources\cua-driver'
}
try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
}
catch {
    # Older hosts may not expose SecurityProtocol; PowerShell 7 uses the OS default.
}

# Trust anchors for the official trycua/cua release. These values are pinned
# here on purpose: nothing downloaded by this script is trusted until it
# matches one of these digests.
$ReleaseVersion = '0.73.7'
$ReleaseTag = 'cua-driver-rs-v0.73.7'
$ReleaseCommit = 'fb3fb6b9a05ac64c9a3775e226814aab2718a0c9'
$ReleasePublishedAt = '2026-12-08T12:17:09Z'
$Repository = 'trycua/cua'
$AssetName = 'cua-driver-rs-0.73.7-windows-x86_64-binary.zip'
$AssetBaseUrl = "https://github.com/$Repository/releases/download/$ReleaseTag"
$ExpectedVersionOutput = 'cua-driver 0.73.7'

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

function Assert-Manifest {
    param([Parameter(Mandatory = $true)]$Manifest)

    if ([int]$Manifest.schemaVersion -ne 1) { throw 'Unsupported manifest schemaVersion.' }
    if ($Manifest.name -cne 'cua-driver') { throw 'Manifest name is not cua-driver.' }
    if ($Manifest.version -cne $ReleaseVersion) { throw "Manifest version is not $ReleaseVersion." }
    if ($Manifest.platform -cne 'win32-x64') { throw 'Manifest platform is not win32-x64.' }
    if ($Manifest.versionOutput -cne $ExpectedVersionOutput) { throw 'Manifest versionOutput does not match the pinned version.' }
    if ($Manifest.source.type -cne 'github-release-asset') { throw 'Manifest source.type is not github-release-asset.' }
    if ($Manifest.source.repository -cne $Repository) { throw 'Manifest source.repository is not trycua/cua.' }
    if ($Manifest.source.releaseTag -cne $ReleaseTag) { throw 'Manifest source.releaseTag does not match the pinned tag.' }
    if ($Manifest.source.commit -cne $ReleaseCommit) { throw 'Manifest source.commit does not match the pinned commit.' }
    if ($Manifest.source.releasePublishedAt -cne $ReleasePublishedAt) { throw 'Manifest releasePublishedAt does not match the pinned release.' }
    if ($Manifest.source.assetName -cne $AssetName) { throw 'Manifest source.assetName does not match the pinned asset.' }
    if ($Manifest.source.assetUrl -cne "$AssetBaseUrl/$AssetName") { throw 'Manifest source.assetUrl does not match the pinned asset URL.' }
    if ($Manifest.source.archive.path -cne $ArchivePin.Path) { throw 'Manifest source.archive.path does not match the pinned archive.' }
    if ([long]$Manifest.source.archive.bytes -ne $ArchivePin.Bytes) { throw 'Manifest source.archive.bytes does not match the pinned archive.' }
    if ($Manifest.source.archive.sha256 -cne $ArchivePin.Sha256) { throw 'Manifest source.archive.sha256 does not match the pinned archive.' }

    if ($Manifest.license.spdx -cne 'MIT') { throw 'Manifest license.spdx is not MIT.' }
    if ($Manifest.license.path -cne $PinnedLicense.Path) { throw 'Manifest license.path is not LICENSE.md.' }
    if ([long]$Manifest.license.bytes -ne $PinnedLicense.Bytes) { throw 'Manifest license.bytes does not match the pinned license.' }
    if ($Manifest.license.sha256 -cne $PinnedLicense.Sha256) { throw 'Manifest license.sha256 does not match the pinned license.' }
    if ($Manifest.license.url -cne $PinnedLicense.Url) { throw 'Manifest license.url does not match the pinned URL.' }

    $manifestEvidence = @($Manifest.evidence)
    if ($manifestEvidence.Count -ne $PinnedEvidence.Count) { throw 'Manifest evidence list has an unexpected number of entries.' }
    foreach ($pin in $PinnedEvidence) {
        $found = @($manifestEvidence | Where-Object { $_.path -ceq $pin.Path })
        if ($found.Count -ne 1) { throw "Manifest evidence must contain exactly one entry for $($pin.Path)." }
        $entry = $found[0]
        if ([long]$entry.bytes -ne $pin.Bytes) { throw "Manifest evidence bytes mismatch for $($pin.Path)." }
        if ($entry.sha256 -cne $pin.Sha256) { throw "Manifest evidence SHA-256 mismatch for $($pin.Path)." }
        if ($entry.url -cne $pin.Url) { throw "Manifest evidence URL mismatch for $($pin.Path)." }
    }

    $notice = $Manifest.thirdPartyNotices
    $noticePin = $PinnedEvidence | Where-Object { $_.Path -eq 'upstream/node-runtime-NOTICE.md' } | Select-Object -First 1
    if ($notice.path -cne $noticePin.Path -or $notice.url -cne $noticePin.Url -or $notice.sha256 -cne $noticePin.Sha256 -or $notice.spdx -cne 'MPL-2.0') {
        throw 'Manifest thirdPartyNotices does not match the pinned MPL-2.0 notice.'
    }

    $files = @($Manifest.files)
    if ($files.Count -eq 0) { throw 'Manifest files list is empty.' }
    $seen = @{}
    foreach ($file in $files) {
        if ($file.path -cnotmatch '^win32-x64/[A-Za-z0-9._-]+$') { throw "Unsafe or unsupported manifest file path: $($file.path)" }
        if ($seen.ContainsKey($file.path)) { throw "Duplicate manifest file path: $($file.path)" }
        $seen[$file.path] = $true
        if ($file.sha256 -cnotmatch '^[0-9a-f]{64}$') { throw "Invalid SHA-256 in manifest for $($file.path)." }
        if ([long]$file.bytes -lt 0) { throw "Invalid byte count in manifest for $($file.path)." }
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
    $output = $stdout.Trim().TrimStart([char]0xFEFF)
    if ($output -cne $ExpectedVersionOutput) {
        throw "Unexpected cua-driver version output: '$output' (expected '$ExpectedVersionOutput')."
    }
    $output
}

function Add-PinnedDownload {
    param([Parameter(Mandatory = $true)][string]$Url, [Parameter(Mandatory = $true)][string]$OutputPath)
    $redirects = 10
    $uri = $Url
    while ($true) {
        if ($redirects -lt 0) { throw "Too many redirects while downloading $Url" }
        $request = [System.Net.HttpWebRequest]::Create($uri)
        $request.UserAgent = 'chiron-cua-driver-packaging/1.0'
        $request.AllowAutoRedirect = $false
        $request.Timeout = 120000
        $response = $request.GetResponse()
        try {
            $status = [int]$response.StatusCode
            if ($status -ge 300 -and $status -lt 400) {
                $location = $response.Headers['Location']
                if ([string]::IsNullOrWhiteSpace($location)) { throw "Redirect without Location from $uri" }
                $baseUri = New-Object System.Uri -ArgumentList $uri
                $uri = (New-Object System.Uri -ArgumentList $baseUri, $location).AbsoluteUri
                $redirects--
                continue
            }
            if ($status -lt 200 -or $status -ge 300) { throw "HTTP $status while downloading $uri" }
            $inputStream = $response.GetResponseStream()
            $outputStream = [System.IO.File]::Open($OutputPath, [System.IO.FileMode]::Create, [System.IO.FileAccess]::Write, [System.IO.FileShare]::None)
            try {
                $inputStream.CopyTo($outputStream)
            }
            finally {
                $outputStream.Dispose()
                $inputStream.Dispose()
            }
            return
        }
        finally {
            $response.Dispose()
        }
    }
}

$staging = Join-Path ([System.IO.Path]::GetTempPath()) ("chiron-cua-driver-" + [guid]::NewGuid().ToString('N'))
try {
    New-Item -ItemType Directory -Force -Path $staging | Out-Null
    $downloadDir = Join-Path $staging 'downloads'
    $extractDir = Join-Path $staging 'extract'
    New-Item -ItemType Directory -Force -Path $downloadDir | Out-Null

    $manifestPath = Join-Path $Destination 'manifest.json'
    if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) {
        throw "Manifest not found: $manifestPath. Run this script from a checkout that contains resources/cua-driver/manifest.json."
    }
    $manifest = Get-Content -Raw -LiteralPath $manifestPath | ConvertFrom-Json
    Assert-Manifest -Manifest $manifest
    $manifestFiles = @($manifest.files)

    # Resolve every pinned file into staging (or reuse an already-verified local
    # copy). Nothing is written to the destination until all checks pass.
    $resolved = @()
    $index = 0
    foreach ($pin in @($PinnedEvidence + @($PinnedLicense))) {
        $target = Join-Path $Destination ($pin.Path -replace '/', '\')
        if (Test-Path -LiteralPath $target -PathType Container) {
            throw "Refusing to replace a directory with a file: $target"
        }
        $useDownload = $Force.IsPresent -or -not (Test-Path -LiteralPath $target -PathType Leaf)
        if ($useDownload) {
            $extension = [System.IO.Path]::GetExtension($pin.Path)
            $tempFile = Join-Path $downloadDir ("download-$index$extension")
            Write-Host "Downloading $($pin.Url)"
            Add-PinnedDownload -Url $pin.Url -OutputPath $tempFile
            Assert-FileMatches -Path $tempFile -Bytes $pin.Bytes -Sha256 $pin.Sha256 -Label $pin.Path
            $resolved += [pscustomobject]@{ Pin = $pin; Target = $target; SourcePath = $tempFile; IsDownload = $true }
        }
        else {
            try {
                Assert-FileMatches -Path $target -Bytes $pin.Bytes -Sha256 $pin.Sha256 -Label $pin.Path
            }
            catch {
                throw "Existing $($pin.Path) is not the pinned upstream file. Rerun with -Force to download and verify a fresh copy. $($_.Exception.Message)"
            }
            $resolved += [pscustomobject]@{ Pin = $pin; Target = $target; SourcePath = $target; IsDownload = $false }
        }
        $index++
    }
    $archivePath = ($resolved | Where-Object { $_.Pin.Path -eq $ArchivePin.Path } | Select-Object -First 1).SourcePath
    $sumsPath = ($resolved | Where-Object { $_.Pin.Path -eq 'upstream/SHA256SUMS' } | Select-Object -First 1).SourcePath
    $releaseManifestPath = ($resolved | Where-Object { $_.Pin.Path -eq 'upstream/release-manifest.json' } | Select-Object -First 1).SourcePath

    # Cross-check the pinned archive against the release's own published
    # checksum list and release manifest.
    $matchingSums = @()
    foreach ($line in Get-Content -LiteralPath $sumsPath) {
        if ($line -match '^([0-9a-fA-F]{64})\s+\*?(.+?)\s*$' -and $Matches[2] -ceq $AssetName) {
            $matchingSums += $Matches[1].ToLowerInvariant()
        }
    }
    if ($matchingSums.Count -ne 1 -or $matchingSums[0] -cne $ArchivePin.Sha256) {
        throw 'The published SHA256SUMS does not contain exactly the pinned digest for the Windows x64 asset.'
    }
    $releaseManifest = Get-Content -Raw -LiteralPath $releaseManifestPath | ConvertFrom-Json
    if ($releaseManifest.version -cne $ReleaseVersion -or $releaseManifest.tag -cne $ReleaseTag -or $releaseManifest.sha -cne $ReleaseCommit) {
        throw 'The upstream release-manifest.json does not match the pinned version, tag, and commit.'
    }
    $releaseAssets = @($releaseManifest.assets | Where-Object { $_.name -ceq $AssetName })
    if ($releaseAssets.Count -ne 1 -or $releaseAssets[0].sha256 -cne $ArchivePin.Sha256 -or [long]$releaseAssets[0].bytes -ne $ArchivePin.Bytes) {
        throw 'The upstream release-manifest.json does not match the pinned Windows x64 archive digest and size.'
    }

    # Check the zip directory before extracting: only flat files, exactly the
    # runtime files listed in the manifest.
    Add-Type -AssemblyName System.IO.Compression.FileSystem
    $zip = [System.IO.Compression.ZipFile]::OpenRead($archivePath)
    $entryNames = @()
    try {
        foreach ($entry in $zip.Entries) {
            if ($entry.FullName -cnotmatch '^[A-Za-z0-9._-]+$') {
                throw "Archive contains an unexpected or unsafe entry: $($entry.FullName)"
            }
            $entryNames += $entry.FullName
        }
    }
    finally {
        $zip.Dispose()
    }
    $expectedNames = @($manifestFiles | ForEach-Object { $_.path.Substring('win32-x64/'.Length) })
    if (@($expectedNames | Select-Object -Unique).Count -ne $expectedNames.Count -or @($entryNames | Select-Object -Unique).Count -ne $entryNames.Count) {
        throw 'Duplicate filenames found in the archive or manifest.'
    }
    $entryNamesSorted = @($entryNames | Sort-Object)
    $expectedNamesSorted = @($expectedNames | Sort-Object)
    if (($entryNamesSorted -join "`n") -cne ($expectedNamesSorted -join "`n")) {
        throw "Archive entries do not exactly match manifest files. Archive: $($entryNamesSorted -join ', '); manifest: $($expectedNamesSorted -join ', ')"
    }

    Expand-Archive -LiteralPath $archivePath -DestinationPath $extractDir
    $extractedItems = @(Get-ChildItem -Force -LiteralPath $extractDir)
    if (@($extractedItems | Where-Object { $_.PSIsContainer }).Count -ne 0 -or $extractedItems.Count -ne $manifestFiles.Count) {
        throw 'Extracted archive does not contain exactly the expected flat files.'
    }
    foreach ($file in $manifestFiles) {
        $name = $file.path.Substring('win32-x64/'.Length)
        Assert-FileMatches -Path (Join-Path $extractDir $name) -Bytes ([long]$file.bytes) -Sha256 $file.sha256 -Label $file.path
    }
    $extractedVersion = Get-VersionOutput -ExePath (Join-Path $extractDir 'cua-driver.exe')
    if ($extractedVersion -cne $ExpectedVersionOutput) { throw 'Extracted cua-driver.exe reported an unexpected version.' }

    # Commit the verified runtime files. Existing unexpected files are never
    # deleted; the operator must remove them (or fix the destination).
    $runtimeDir = Join-Path $Destination 'win32-x64'
    if (Test-Path -LiteralPath $runtimeDir -PathType Leaf) { throw "Runtime path is a file, not a directory: $runtimeDir" }
    New-Item -ItemType Directory -Force -Path $runtimeDir | Out-Null
    $knownRuntimeNames = @($expectedNames)
    $presentRuntimeNames = @(Get-ChildItem -Force -LiteralPath $runtimeDir | ForEach-Object {
        if ($_.PSIsContainer) { throw "Unexpected directory in runtime folder: $($_.Name)" }
        $_.Name
    })
    $unexpectedRuntime = @($presentRuntimeNames | Where-Object { $knownRuntimeNames -notcontains $_ })
    if ($unexpectedRuntime.Count -gt 0) {
        throw "Unexpected files in ${runtimeDir}: $($unexpectedRuntime -join ', '). Remove them before fetching."
    }
    foreach ($file in $manifestFiles) {
        $name = $file.path.Substring('win32-x64/'.Length)
        $target = Join-Path $runtimeDir $name
        $tempTarget = Join-Path $runtimeDir ("{0}.fetch-{1}.tmp" -f $name, [guid]::NewGuid().ToString('N'))
        try {
            Copy-Item -LiteralPath (Join-Path $extractDir $name) -Destination $tempTarget -Force
            Assert-FileMatches -Path $tempTarget -Bytes ([long]$file.bytes) -Sha256 $file.sha256 -Label $file.path
            Move-Item -LiteralPath $tempTarget -Destination $target -Force
        }
        finally {
            if (Test-Path -LiteralPath $tempTarget) { Remove-Item -LiteralPath $tempTarget -Force -ErrorAction SilentlyContinue }
        }
    }

    # Commit verified upstream/evidence and license files.
    foreach ($item in $resolved) {
        $target = $item.Target
        $alreadyMatches = $false
        if (Test-Path -LiteralPath $target -PathType Leaf) {
            try {
                Assert-FileMatches -Path $target -Bytes $item.Pin.Bytes -Sha256 $item.Pin.Sha256 -Label $item.Pin.Path
                $alreadyMatches = $true
            }
            catch { $alreadyMatches = $false }
        }
        if ($alreadyMatches) { continue }
        $targetDir = Split-Path -Parent $target
        New-Item -ItemType Directory -Force -Path $targetDir | Out-Null
        $tempTarget = Join-Path $targetDir ("{0}.fetch-{1}.tmp" -f (Split-Path -Leaf $target), [guid]::NewGuid().ToString('N'))
        try {
            Copy-Item -LiteralPath $item.SourcePath -Destination $tempTarget -Force
            Assert-FileMatches -Path $tempTarget -Bytes $item.Pin.Bytes -Sha256 $item.Pin.Sha256 -Label $item.Pin.Path
            Move-Item -LiteralPath $tempTarget -Destination $target -Force
        }
        finally {
            if (Test-Path -LiteralPath $tempTarget) { Remove-Item -LiteralPath $tempTarget -Force -ErrorAction SilentlyContinue }
        }
    }

    Write-Host "Fetched and verified cua-driver $ReleaseVersion into $Destination"
}
catch {
    [Console]::Error.WriteLine("cua-driver fetch failed: " + $_.Exception.Message)
    exit 1
}
finally {
    if (Test-Path -LiteralPath $staging) {
        Remove-Item -LiteralPath $staging -Recurse -Force -ErrorAction SilentlyContinue
    }
}

$verifyScript = Join-Path $PSScriptRoot 'verify-cua-driver.ps1'
if (-not (Test-Path -LiteralPath $verifyScript -PathType Leaf)) {
    throw "Verification script not found: $verifyScript"
}
& $verifyScript -Root $Destination
if ($LASTEXITCODE -ne 0) { exit 1 }
exit 0
