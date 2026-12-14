# Chiron 桌面端「开机自启 + 崩溃重启」（Windows）

> 适用：把 Chiron 桌面程序常驻在一台 Windows 主机上，作为团队服务端。
> 用**任务计划程序**而不是 Windows 服务：Chiron 是 Electron 应用，需要交互式用户会话
> （服务运行在 Session 0，GUI/托盘不可用）。因此主机需要保持该用户登录（可配置自动登录）。

## 安装

管理员 PowerShell：

```powershell
.\deploy\windows\install-autostart.ps1 `
  -AppPath "$env:LOCALAPPDATA\Programs\Chiron\Chiron.exe"
```

不传 `-AppPath` 时会依次尝试：

- `%LOCALAPPDATA%\Programs\Chiron\Chiron.exe`
- `%PROGRAMFILES%\Chiron\Chiron.exe`
- `%PROGRAMFILES(X86)%\Chiron\Chiron.exe`

脚本会：

1. 创建 `Chiron` 计划任务：**当前用户登录时启动**、最高权限、失败每分钟重启（不限次数）；
2. 立即启动一次（若已在运行则跳过）；
3. 打印任务状态与数据目录。

> 为什么用「登录时」而不是「开机时」：`-AtStartup` 的任务在无人登录时无法显示
> Electron 窗口；若主机配置了自动登录，二者效果等价。

## 卸载

```powershell
.\deploy\windows\uninstall-autostart.ps1
```

## 检查

```powershell
Get-ScheduledTask -TaskName Chiron | Get-ScheduledTaskInfo
Get-Process Chiron -ErrorAction SilentlyContinue
```

## 备份 / 升级 / 反代

停机备份：`.\deploy\windows\backup.ps1 -BackupDir D:\ChironBackups`，**必须先退出
Chiron**（运行中复制 PGDATA 会损坏）。备份含用户数据与密文配置；`APP_SECRET` /
`KMS_KEK_KEYS` 不在其中，需单独托管。

升级、恢复、日志、团队 Web 反代与验收的完整流程见
[运维手册](../../docs/ops-runbook.md)（团队 Web 见第 8 节）。

单机部署没有副本冗余：主机宕机 = 服务中断。自动更新只校验同一发布仓库的 SHA-512，
未接入发布签名（H51）。
