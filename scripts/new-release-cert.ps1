<#
.SYNOPSIS
    Generate the Chiron production self-signed RSA code-signing certificate.

.DESCRIPTION
    Creates one RSA-3072 code-signing certificate with SHA-256, Code Signing EKU
    and DigitalSignature key usage. The PFX and its password are written OUTSIDE
    the repository (the script refuses an output directory inside the repo).
    The public DER certificate can be written into the repository for pinning.

    This script never prints or stores the password in the repository. It stops
    with an error if any output would overwrite an existing PFX unless -Force is
    supplied. Use -Force only for an intentional rotation; old clients still
    trust the old pinned certificate until a bridge release ships both pins.

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts\new-release-cert.ps1 `
      -OutDir "$env:USERPROFILE\.chiron\codesign\chiron-release" `
      -PublicCertPath "rust\crates\chiron-update\trust\chiron-release-codesign.cer"
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$OutDir,
    [string]$PublicCertPath,
    [int]$Years = 5,
    [string]$Subject = 'CN=Chiron Release Signing, O=Athenavi',
    [switch]$Force
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$repoRoot = [IO.Path]::GetFullPath((Split-Path -Parent $PSScriptRoot))
$outFull = [IO.Path]::GetFullPath($OutDir)
$repoPrefix = $repoRoot.TrimEnd('\') + '\'
if ($outFull -eq $repoRoot -or $outFull.StartsWith($repoPrefix, [StringComparison]::OrdinalIgnoreCase)) {
    throw "OutDir must be outside the repository: $outFull"
}
if ($Years -lt 1 -or $Years -gt 20) {
    throw "Years must be between 1 and 20"
}

New-Item -ItemType Directory -Force -Path $outFull | Out-Null
$pfxPath = Join-Path $outFull 'chiron-release-signing.pfx'
$passwordPath = Join-Path $outFull 'chiron-release-signing.password'
$readmePath = Join-Path $outFull 'README.txt'

if ((Test-Path -LiteralPath $pfxPath) -and -not $Force) {
    throw "PFX already exists at $pfxPath. Use -Force only for an intentional rotation."
}

$cert = $null
$created = $false
try {
    $cert = New-SelfSignedCertificate `
        -Type CodeSigningCert `
        -Subject $Subject `
        -FriendlyName 'Chiron Release Signing' `
        -KeyAlgorithm RSA `
        -KeyLength 3072 `
        -HashAlgorithm SHA256 `
        -KeyUsage DigitalSignature `
        -KeyExportPolicy Exportable `
        -NotBefore (Get-Date).AddMinutes(-5) `
        -NotAfter (Get-Date).AddYears($Years) `
        -CertStoreLocation 'Cert:\CurrentUser\My'
    $created = $true

    $random = New-Object byte[] 36
    $rng = [Security.Cryptography.RandomNumberGenerator]::Create()
    try {
        $rng.GetBytes($random)
    } finally {
        $rng.Dispose()
    }
    $password = [Convert]::ToBase64String($random)
    $secure = ConvertTo-SecureString -String $password -AsPlainText -Force

    Export-PfxCertificate -Cert $cert -FilePath $pfxPath -Password $secure | Out-Null
    [IO.File]::WriteAllText($passwordPath, $password, [Text.Encoding]::ASCII)

    $identity = [Security.Principal.WindowsIdentity]::GetCurrent().Name
    foreach ($secretPath in @($pfxPath, $passwordPath)) {
        & icacls.exe $secretPath /inheritance:r /grant:r "${identity}:(F)" | Out-Null
        if ($LASTEXITCODE -ne 0) {
            Write-Warning "icacls could not restrict $secretPath; restrict its ACL manually."
        }
    }

    $sha = [Security.Cryptography.SHA256]::Create()
    try {
        $fingerprint = (($sha.ComputeHash($cert.RawData) | ForEach-Object { $_.ToString('x2') }) -join '')
    } finally {
        $sha.Dispose()
    }

    $cerFull = $null
    if ($PublicCertPath) {
        $cerFull = if ([IO.Path]::IsPathRooted($PublicCertPath)) {
            [IO.Path]::GetFullPath($PublicCertPath)
        } else {
            [IO.Path]::GetFullPath((Join-Path $repoRoot $PublicCertPath))
        }
        $cerParent = Split-Path -Parent $cerFull
        if ($cerParent) {
            New-Item -ItemType Directory -Force -Path $cerParent | Out-Null
        }
        Export-Certificate -Cert $cert -FilePath $cerFull -Type CERT | Out-Null
    }

    $readme = @(
        'Chiron production release signing material'
        ''
        "Subject:               $($cert.Subject)"
        "Certificate SHA-256:   $fingerprint"
        "Certificate SHA-1:     $($cert.Thumbprint)"
        "Not before:            $($cert.NotBefore.ToString('o'))"
        "Not after:             $($cert.NotAfter.ToString('o'))"
        ''
        'Files:'
        "  $pfxPath  (private key; NEVER commit)"
        "  $passwordPath  (PFX password; NEVER commit)"
        if ($cerFull) { "  $cerFull  (public certificate; safe to commit)" }
        ''
        'GitHub Actions secrets (Protect with the release environment):'
        '  CHIRON_RELEASE_PFX_BASE64 = base64 of the PFX'
        '  CHIRON_RELEASE_PFX_PASSWORD = contents of the password file'
        ''
        'Keep an offline backup. Losing the private key prevents signing new releases.'
    ) -join "`r`n"
    [IO.File]::WriteAllText($readmePath, $readme + "`r`n", (New-Object Text.UTF8Encoding($false)))

    $summary = [ordered]@{
        subject = $cert.Subject
        certificateSha256 = $fingerprint
        certificateSha1 = $cert.Thumbprint
        notBefore = $cert.NotBefore.ToString('o')
        notAfter = $cert.NotAfter.ToString('o')
        pfxPath = $pfxPath
        passwordPath = $passwordPath
        publicCertPath = $cerFull
    }
    $summary | ConvertTo-Json -Compress
} finally {
    if ($created -and $cert) {
        Remove-Item -LiteralPath ("Cert:\CurrentUser\My\" + $cert.Thumbprint) -Force -ErrorAction SilentlyContinue
    }
}
