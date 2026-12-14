# 启用 Windows Projected File System（ProjFS）—— P3 PoC 的前置条件
#
# 用法（**必须**在管理员 PowerShell 里跑）：
#   powershell -ExecutionPolicy Bypass -File scripts\projfs_enable.ps1
#
# 为什么需要它：ProjFS 是 Windows 的**可选功能**，默认不安装；
# `%SystemRoot%\System32\ProjectedFSLib.dll` 不存在时，任何 provider（包括
# 未来的零拷贝影子实现）都无法加载 —— 引擎侧 `app/shadow/clone.py::projfs_available`
# 就是靠这个 DLL 判断"能不能用"。
#
# 启用后可能需要重启；之后跑 `python-engine` 的 `clone.projfs_available()` 应返回 True。
# 是否真的要做零拷贝影子，取决于 docs/plan.md 里的 PF-1 决策 —— 在此之前只保留
# 能力探测，四条门禁不预先验证。
#
# 编码约定（不要改）：本文件的**字符串字面量必须是 ASCII**。UTF-8 无 BOM 的 .ps1
# 在 Windows PowerShell 5.1 下按 CP936 解码，中文字符的字节序列会吞掉结尾引号，
# 导致整个脚本解析失败（scripts/check_source_encoding.py 又禁止加 BOM 来规避）。
# 注释里的中文是安全的，前提是行尾保持 CRLF —— 裸 LF 会让中文连换行一起吞掉，
# 下一行代码被并进注释。

$ErrorActionPreference = 'Stop'

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Error "Administrator rights required: reopen PowerShell as Administrator and run this script again."
    exit 1
}

$feature = 'Client-ProjFS'
Write-Host "== Querying $feature =="
$state = (Get-WindowsOptionalFeature -Online -FeatureName $feature).State
Write-Host "Current state: $state"

if ($state -ne 'Enabled') {
    Write-Host "== Enabling $feature =="
    $result = Enable-WindowsOptionalFeature -Online -FeatureName $feature -All -NoRestart
    Write-Host "Result: RestartNeeded=$($result.RestartNeeded)"
} else {
    Write-Host "Already enabled, nothing to change."
}

$dll = Join-Path $env:SystemRoot 'System32\ProjectedFSLib.dll'
if (Test-Path $dll) {
    Write-Host "OK: $dll is present - engine probe will report projfs=true"
} else {
    Write-Host "Not ready: $dll does not exist yet. Reboot first if RestartNeeded=True, then verify again."
    Write-Host "Verify with: Test-Path $dll"
}
