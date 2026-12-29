<#
.SYNOPSIS
    Generate a self-signed Windows code signing certificate without any personal data.

.DESCRIPTION
    For projects without a CA-issued certificate: create a self-signed code signing
    certificate, export a password-protected .pfx (upload as WIN_CSC_LINK) and a
    public .cer (hand out to machines that should trust the publisher).

    Outputs (default: %USERPROFILE%\.chiron\codesign):
      chiron-selfsigned.pfx   private key + cert; base64 -> secret WIN_CSC_LINK
      chiron-selfsigned.cer   public certificate; import on machines running the app
      password.txt            pfx password        -> secret WIN_CSC_KEY_PASSWORD
      README.txt              thumbprint, validity and handling notes

    NEVER commit the .pfx or password.txt. Losing them means rotating both secrets
    and redistributing the .cer.

    CI: desktop.yml detects a self-signed cert (Subject == Issuer), exports its public
    part and imports it into the runner's CurrentUser\Root store so that
    `signtool verify /pa` passes. This does NOT remove SmartScreen warnings on end
    user machines; see docs/release-signing.md (path D).

.PARAMETER OutDir
    Output directory. Default: %USERPROFILE%\.chiron\codesign

.PARAMETER Years
    Certificate validity in years. Default: 3

.PARAMETER Force
    Overwrite existing output files (rotates the certificate).

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts\new-codesign-cert.ps1
#>
[CmdletBinding()]
param(
    [string]$OutDir = (Join-Path $env:USERPROFILE '.chiron\codesign'),
    [int]$Years = 3,
    [switch]$Force
)

$ErrorActionPreference = 'Stop'

$pfx = Join-Path $OutDir 'chiron-selfsigned.pfx'
$cer = Join-Path $OutDir 'chiron-selfsigned.cer'
if (-not $Force -and (Test-Path -LiteralPath $pfx)) {
    Write-Host "certificate already exists: $pfx (pass -Force to rotate)"
    exit 1
}
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

$name = 'Chiron Self-Signed Code Signing'
$cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject "CN=$name" -FriendlyName $name `
    -KeyAlgorithm RSA -KeyLength 3072 -HashAlgorithm SHA256 -KeyUsage DigitalSignature `
    -NotBefore (Get-Date).AddMinutes(-5) -NotAfter (Get-Date).AddYears($Years) `
    -CertStoreLocation Cert:\CurrentUser\My
try {
    $password = 'Chiron-' + [Guid]::NewGuid().ToString('N') + [Guid]::NewGuid().ToString('N').Substring(0, 8)
    $secure = ConvertTo-SecureString -String $password -AsPlainText -Force
    Export-PfxCertificate -Cert $cert -FilePath $pfx -Password $secure | Out-Null
    Export-Certificate -Cert $cert -FilePath $cer | Out-Null
    [IO.File]::WriteAllText((Join-Path $OutDir 'password.txt'), $password)

    $readme = @(
        'Chiron self-signed code signing certificate'
        ''
        "Subject:    $($cert.Subject)"
        "Thumbprint: $($cert.Thumbprint)"
        "Not after:  $($cert.NotAfter.ToString('o'))"
        ''
        'Files:'
        '  chiron-selfsigned.pfx  private key + cert -> GitHub secret WIN_CSC_LINK (base64)'
        '  password.txt           pfx password        -> GitHub secret WIN_CSC_KEY_PASSWORD'
        '  chiron-selfsigned.cer  public cert         -> import on machines that trust the publisher'
        ''
        'Never commit the .pfx or password.txt. Back them up.'
    ) -join "`r`n"
    [IO.File]::WriteAllText((Join-Path $OutDir 'README.txt'), $readme + "`r`n")

    Write-Host "subject:    $($cert.Subject)"
    Write-Host "thumbprint: $($cert.Thumbprint)"
    Write-Host "not after:  $($cert.NotAfter.ToString('o'))"
    Write-Host "pfx:        $pfx"
    Write-Host "cer:        $cer"
    Write-Host "password:   $(Join-Path $OutDir 'password.txt')"
} finally {
    # Do not leave the private key in the user's certificate store; the pfx is the copy.
    Remove-Item -Path "Cert:\CurrentUser\My\$($cert.Thumbprint)" -Force -ErrorAction SilentlyContinue
}
