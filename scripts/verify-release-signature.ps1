<#
.SYNOPSIS
    Verify release Authenticode signatures and the pinned certificate without modifying the trust store.

.DESCRIPTION
    The primary check is the Rust chiron-update pinned Authenticode verifier
    (chiron-update-tool verify-file), which checks the PE digest, the CMS
    signature, and the certificate chain using only the committed public
    certificate as the trust anchor. It does not require the user or CI runner
    to import the self-signed certificate into Windows. The script also checks
    the signer certificate SHA-256 and the presence of a timestamp.

    -UseSignTool additionally asks signtool verify /pa to validate the OS trust
    chain. That can fail on a clean machine because the self-signed certificate
    is not in Root; it is reported as a warning unless -RequireSystemTrust is
    supplied. The full cryptographic verification is already done before that
    optional check.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string[]]$Path,
    [string]$CertificatePath,
    [string]$TrustSha256File,
    [string]$VerifierPath,
    [string]$SignTool,
    [switch]$UseSignTool,
    [switch]$RequireSystemTrust
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$repoRoot = Split-Path -Parent $PSScriptRoot
if (-not $CertificatePath) {
    $CertificatePath = Join-Path $repoRoot 'rust\crates\chiron-update\trust\chiron-release-codesign.cer'
}
if (-not $TrustSha256File) {
    $TrustSha256File = Join-Path $repoRoot 'rust\crates\chiron-update\trust\chiron-release-codesign.sha256'
}
if (-not $VerifierPath) {
    $candidates = @(
        (Join-Path $repoRoot 'rust\target\release\chiron-update-tool.exe'),
        (Join-Path $repoRoot 'rust\target\debug\chiron-update-tool.exe')
    )
    $VerifierPath = $candidates | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1
}
if (-not $VerifierPath -or -not (Test-Path -LiteralPath $VerifierPath -PathType Leaf)) {
    throw 'chiron-update-tool.exe not found; pass -VerifierPath.'
}
$VerifierPath = [IO.Path]::GetFullPath($VerifierPath)
$CertificatePath = [IO.Path]::GetFullPath($CertificatePath)
$TrustSha256File = [IO.Path]::GetFullPath($TrustSha256File)
if (-not (Test-Path -LiteralPath $CertificatePath -PathType Leaf)) { throw "certificate not found: $CertificatePath" }
if (-not (Test-Path -LiteralPath $TrustSha256File -PathType Leaf)) { throw "pin file not found: $TrustSha256File" }
$expectedSha256 = @(
    Get-Content -LiteralPath $TrustSha256File |
        ForEach-Object { $_.Trim() } |
        Where-Object { $_ -and -not $_.StartsWith('#') }
)[0].ToLowerInvariant()
if ($expectedSha256 -notmatch '^[0-9a-f]{64}$') { throw 'trust pin file does not contain a SHA-256' }

function Get-FileTargets([string[]]$Paths) {
    $list = New-Object System.Collections.Generic.List[string]
    foreach ($item in $Paths) {
        $full = [IO.Path]::GetFullPath($item)
        if (Test-Path -LiteralPath $full -PathType Container) {
            Get-ChildItem -LiteralPath $full -File -Filter '*.exe' | ForEach-Object { $list.Add($_.FullName) }
        } elseif (Test-Path -LiteralPath $full -PathType Leaf) {
            $list.Add($full)
        } else {
            throw "verify target not found: $full"
        }
    }
    $unique = $list | Select-Object -Unique
    if (-not $unique) { throw 'No .exe files to verify.' }
    return @($unique)
}

function Get-CertSha256($certificate) {
    $sha = [Security.Cryptography.SHA256]::Create()
    try {
        return (($sha.ComputeHash($certificate.RawData) | ForEach-Object { $_.ToString('x2') }) -join '')
    } finally {
        $sha.Dispose()
    }
}

function Resolve-SignTool {
    if ($SignTool) {
        if (-not (Test-Path -LiteralPath $SignTool -PathType Leaf)) { throw "signtool not found: $SignTool" }
        return [IO.Path]::GetFullPath($SignTool)
    }
    $onPath = Get-Command 'signtool.exe' -ErrorAction SilentlyContinue
    if ($onPath) { return $onPath.Source }
    $kitsRoot = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
    if (Test-Path -LiteralPath $kitsRoot) {
        $found = Get-ChildItem -LiteralPath $kitsRoot -Directory |
            Sort-Object Name -Descending |
            ForEach-Object {
                $candidate = Join-Path $_.FullName 'x64\signtool.exe'
                if (Test-Path -LiteralPath $candidate -PathType Leaf) { $candidate }
            } |
            Select-Object -First 1
        if ($found) { return $found }
    }
    throw 'signtool.exe not found: install the Windows SDK or pass -SignTool.'
}

$targets = Get-FileTargets -Paths $Path
$cert = New-Object Security.Cryptography.X509Certificates.X509Certificate2($CertificatePath)
$actualCertSha256 = Get-CertSha256 $cert
if ($actualCertSha256 -ne $expectedSha256) {
    throw "public certificate SHA-256 $actualCertSha256 does not match committed pin $expectedSha256"
}

foreach ($file in $targets) {
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $verifyOutput = & $VerifierPath verify-file --path $file 2>&1 | Out-String
        $verifyCode = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $previous
    }
    if ($verifyCode -ne 0) {
        throw "pinned Authenticode verification failed for ${file}: $($verifyOutput.Trim())"
    }

    $auth = Get-AuthenticodeSignature -LiteralPath $file
    if (-not $auth.SignerCertificate) { throw "unsigned file: $file" }
    $signerSha256 = Get-CertSha256 $auth.SignerCertificate
    if ($signerSha256 -ne $expectedSha256) {
        throw "signer certificate mismatch for ${file} ($signerSha256)"
    }
    if (-not $auth.TimeStamperCertificate) {
        throw "signature has no timestamp for $file"
    }

    $systemTrust = ($auth.Status -eq 'Valid')
    if (-not $systemTrust) {
        if ($RequireSystemTrust) {
            throw "system trust verification failed for ${file}: $($auth.Status) $($auth.StatusMessage)"
        }
        Write-Warning "Windows trust store does not yet trust the self-signed certificate for ${file}; import the public certificate to change that. Pinned cryptographic verification passed."
    }

    if ($UseSignTool -or $RequireSystemTrust) {
        $tool = Resolve-SignTool
        $arguments = @('verify', '/pa', '/v', $file)
        $previous = $ErrorActionPreference
        $ErrorActionPreference = 'Continue'
        try {
            $signtoolOutput = & $tool @arguments 2>&1 | Out-String
            $signtoolCode = $LASTEXITCODE
        } finally {
            $ErrorActionPreference = $previous
        }
        if ($signtoolCode -ne 0) {
            if ($RequireSystemTrust) {
                throw "signtool verify failed for ${file} (exit $signtoolCode): $($signtoolOutput.Trim())"
            }
            Write-Warning "signtool verify /pa did not trust the self-signed certificate for ${file}; pinned verification passed."
        } elseif ($signtoolOutput -notmatch '(?i)timestamp|\u65f6\u95f4\u6233') {
            throw "signtool reported no timestamp for $file"
        }
    }
    Write-Host "verified: $file (certificate SHA-256 $signerSha256, timestamp present, pinned chain)"
}
