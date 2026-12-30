<#
.SYNOPSIS
    Sign an unsigned update manifest payload with the pinned project certificate.

.DESCRIPTION
    Produces the small JSON envelope expected by chiron-update:
      { "format": "chiron-update-envelope/1", "payload": "<base64>", "signature": "<base64>" }
    The signature is RSA PKCS#1 v1.5 / SHA-256 over the exact bytes
    "chiron-update-manifest-v1:" + payload. The private key is read from a PFX
    outside the repository (path or base64) and never printed.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$PayloadPath,
    [Parameter(Mandatory = $true)][string]$OutputPath,
    [string]$PfxPath,
    [string]$PfxBase64,
    [string]$PasswordFile
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

function Resolve-PfxAndPassword {
    param([string]$PfxPath, [string]$PfxBase64)
    $tempPfx = $null
    $pfxFile = $null
    $inline = $PfxBase64
    if (-not $inline -and $env:CHIRON_RELEASE_PFX_BASE64) {
        $inline = $env:CHIRON_RELEASE_PFX_BASE64
    }
    if ($PfxPath) {
        $pfxFile = [IO.Path]::GetFullPath($PfxPath)
        if (-not (Test-Path -LiteralPath $pfxFile -PathType Leaf)) { throw "PFX not found: $pfxFile" }
    } elseif ($inline) {
        try {
            $bytes = [Convert]::FromBase64String($inline.Trim())
        } catch {
            throw 'PFX base64 is invalid'
        }
        $tempPfx = Join-Path ([IO.Path]::GetTempPath()) ('chiron-release-' + [Guid]::NewGuid().ToString('N') + '.pfx')
        [IO.File]::WriteAllBytes($tempPfx, $bytes)
        $pfxFile = $tempPfx
    } else {
        throw 'No release PFX supplied: use -PfxPath, -PfxBase64, or CHIRON_RELEASE_PFX_BASE64.'
    }
    $password = $null
    if ($PasswordFile) {
        $password = (Get-Content -Raw -LiteralPath $PasswordFile).Trim()
    } elseif ($env:CHIRON_RELEASE_PFX_PASSWORD) {
        $password = $env:CHIRON_RELEASE_PFX_PASSWORD
    }
    if (-not $password) {
        throw 'No PFX password supplied: use -PasswordFile or CHIRON_RELEASE_PFX_PASSWORD.'
    }
    return @{ PfxFile = $pfxFile; TempPfx = $tempPfx; Password = $password }
}

$payloadFull = [IO.Path]::GetFullPath($PayloadPath)
$outputFull = [IO.Path]::GetFullPath($OutputPath)
if (-not (Test-Path -LiteralPath $payloadFull -PathType Leaf)) {
    throw "Payload not found: $payloadFull"
}
$null = Get-Content -Raw -LiteralPath $payloadFull | ConvertFrom-Json
$material = Resolve-PfxAndPassword -PfxPath $PfxPath -PfxBase64 $PfxBase64
$cert = $null
$imported = $false
try {
    $secure = ConvertTo-SecureString -String $material.Password -AsPlainText -Force
    $certs = Import-PfxCertificate -FilePath $material.PfxFile -Password $secure -CertStoreLocation 'Cert:\CurrentUser\My'
    $cert = @($certs) | Where-Object { $_.HasPrivateKey } | Select-Object -First 1
    if (-not $cert) { throw 'The PFX did not yield a certificate with a private key.' }
    $imported = $true

    $payloadBytes = [IO.File]::ReadAllBytes($payloadFull)
    $prefix = [Text.Encoding]::UTF8.GetBytes('chiron-update-manifest-v1:')
    $signed = New-Object byte[] ($prefix.Length + $payloadBytes.Length)
    [Array]::Copy($prefix, 0, $signed, 0, $prefix.Length)
    [Array]::Copy($payloadBytes, 0, $signed, $prefix.Length, $payloadBytes.Length)

    $rsa = [Security.Cryptography.X509Certificates.RSACertificateExtensions]::GetRSAPrivateKey($cert)
    if (-not $rsa) { throw 'The certificate has no RSA private key.' }
    try {
        $signature = $rsa.SignData(
            $signed,
            [Security.Cryptography.HashAlgorithmName]::SHA256,
            [Security.Cryptography.RSASignaturePadding]::Pkcs1
        )
    } finally {
        $rsa.Dispose()
    }

    $envelope = [ordered]@{
        format    = 'chiron-update-envelope/1'
        payload   = [Convert]::ToBase64String($payloadBytes)
        signature = [Convert]::ToBase64String($signature)
    } | ConvertTo-Json -Compress
    $parent = Split-Path -Parent $outputFull
    if ($parent) { New-Item -ItemType Directory -Force -Path $parent | Out-Null }
    [IO.File]::WriteAllText($outputFull, $envelope + "`n", (New-Object Text.UTF8Encoding($false)))
    Write-Host "signed update manifest envelope: $outputFull"
} finally {
    if ($imported -and $cert) {
        Remove-Item -LiteralPath ("Cert:\CurrentUser\My\" + $cert.Thumbprint) -Force -ErrorAction SilentlyContinue
    }
    if ($material.TempPfx -and (Test-Path -LiteralPath $material.TempPfx)) {
        Remove-Item -LiteralPath $material.TempPfx -Force -ErrorAction SilentlyContinue
    }
}
