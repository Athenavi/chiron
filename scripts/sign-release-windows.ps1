<#
.SYNOPSIS
    Authenticode-sign release PE files with the project release certificate.

.DESCRIPTION
    Uses SHA-256 + RFC3161 timestamp and the certificate thumbprint after a
    temporary import into CurrentUser\My. The PFX/password may be supplied via
    parameters or the CHIRON_RELEASE_PFX_BASE64 / CHIRON_RELEASE_PFX_PASSWORD
    environment variables (CI secrets). Nothing secret is printed or written to
    the repository.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string[]]$Path,
    [string]$PfxPath,
    [string]$PfxBase64,
    [string]$PasswordFile,
    [string]$TimeStampServer = 'http://timestamp.digicert.com',
    [string]$SignTool
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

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

function Resolve-Targets([string[]]$Paths) {
    $list = New-Object System.Collections.Generic.List[string]
    foreach ($item in $Paths) {
        $full = [IO.Path]::GetFullPath($item)
        if (Test-Path -LiteralPath $full -PathType Container) {
            Get-ChildItem -LiteralPath $full -File -Filter '*.exe' | ForEach-Object { $list.Add($_.FullName) }
        } elseif (Test-Path -LiteralPath $full -PathType Leaf) {
            $list.Add($full)
        } else {
            throw "sign target not found: $full"
        }
    }
    $unique = $list | Select-Object -Unique
    if (-not $unique) { throw 'No .exe files to sign.' }
    return @($unique)
}

$tool = Resolve-SignTool
$targets = Resolve-Targets -Paths $Path

$tempPfx = $null
$pfxFile = $null
$inline = $PfxBase64
if (-not $inline -and $env:CHIRON_RELEASE_PFX_BASE64) { $inline = $env:CHIRON_RELEASE_PFX_BASE64 }
if ($PfxPath) {
    $pfxFile = [IO.Path]::GetFullPath($PfxPath)
    if (-not (Test-Path -LiteralPath $pfxFile -PathType Leaf)) { throw "PFX not found: $pfxFile" }
} elseif ($inline) {
    try { $bytes = [Convert]::FromBase64String($inline.Trim()) } catch { throw 'PFX base64 is invalid' }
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
if (-not $password) { throw 'No PFX password supplied: use -PasswordFile or CHIRON_RELEASE_PFX_PASSWORD.' }

$cert = $null
$imported = $false
try {
    $secure = ConvertTo-SecureString -String $password -AsPlainText -Force
    $certs = Import-PfxCertificate -FilePath $pfxFile -Password $secure -CertStoreLocation 'Cert:\CurrentUser\My'
    $cert = @($certs) | Where-Object { $_.HasPrivateKey } | Select-Object -First 1
    if (-not $cert) { throw 'The PFX did not yield a certificate with a private key.' }
    $imported = $true

    foreach ($file in $targets) {
        $arguments = @(
            'sign', '/fd', 'sha256', '/tr', $TimeStampServer, '/td', 'sha256',
            '/sha1', $cert.Thumbprint, $file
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
            throw "signtool sign failed for $file (exit $code): $($output.Trim())"
        }
        Write-Host "signed: $file"
    }
} finally {
    if ($imported -and $cert) {
        Remove-Item -LiteralPath ("Cert:\CurrentUser\My\" + $cert.Thumbprint) -Force -ErrorAction SilentlyContinue
    }
    if ($tempPfx -and (Test-Path -LiteralPath $tempPfx)) {
        Remove-Item -LiteralPath $tempPfx -Force -ErrorAction SilentlyContinue
    }
}
