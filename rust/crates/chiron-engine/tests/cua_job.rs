//! Windows Job Object 进程树清理测试（`McpClient` 层）。
//!
//! 测试用一个 PowerShell 脚本充当 MCP 服务端：它在处理任何请求之前先启动一个长寿命子进程
//! （模拟 `cua-driver-uia.exe`），把自己的 PID 与 helper 的 PID 写到文件，然后实现最小的
//! `initialize` / `tools/list` / `tools/call` 协议。测试验证 `shutdown` 与取消/超时终止会话后，
//! 服务端和它的后代 helper 都被 Job（`KILL_ON_JOB_CLOSE`）回收——不是只杀掉直接子进程。

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use chiron_engine::CancelHandle;
use chiron_engine::mcp::{McpClient, McpClientConfig};

const FAKE_SERVER: &str = r#"
$ErrorActionPreference = 'Stop'
$helperInfo = New-Object System.Diagnostics.ProcessStartInfo
$helperInfo.FileName = "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe"
$helperInfo.Arguments = '-NoProfile -NonInteractive -Command "Start-Sleep -Seconds 600"'
$helperInfo.UseShellExecute = $false
$helperInfo.CreateNoWindow = $true
$helper = [System.Diagnostics.Process]::Start($helperInfo)
[System.IO.File]::WriteAllText($env:CUA_JOB_HELPER_PID_FILE, [string]$helper.Id)
[System.IO.File]::WriteAllText($env:CUA_JOB_SERVER_PID_FILE, [string]$PID)
$reader = New-Object System.IO.StreamReader([Console]::OpenStandardInput())
$writer = [Console]::Out
while ($true) {
    $line = $reader.ReadLine()
    if ($null -eq $line) { break }
    if ($line.Trim().Length -eq 0) { continue }
    $message = $line | ConvertFrom-Json
    if ($null -eq $message.method) { continue }
    if ($message.method -eq 'initialize') {
        $result = @{ protocolVersion = '2025-06-18'; capabilities = @{}; serverInfo = @{ name = 'ps-fake'; version = '0.1' } }
        $writer.WriteLine((@{ jsonrpc = '2.0'; id = $message.id; result = $result } | ConvertTo-Json -Compress -Depth 8))
        $writer.Flush()
    } elseif ($message.method -eq 'tools/list') {
        $result = @{ tools = @(
            @{ name = 'echo'; description = 'echo'; inputSchema = @{ type = 'object' } },
            @{ name = 'hang'; description = 'hang'; inputSchema = @{ type = 'object' } }
        ) }
        $writer.WriteLine((@{ jsonrpc = '2.0'; id = $message.id; result = $result } | ConvertTo-Json -Compress -Depth 8))
        $writer.Flush()
    } elseif ($message.method -eq 'tools/call') {
        if ($message.params.name -eq 'hang') { continue }
        $result = @{ content = @(@{ type = 'text'; text = 'ok' }); isError = $false }
        $writer.WriteLine((@{ jsonrpc = '2.0'; id = $message.id; result = $result } | ConvertTo-Json -Compress -Depth 8))
        $writer.Flush()
    }
}
"#;

fn powershell() -> PathBuf {
    let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    PathBuf::from(root)
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe")
}

fn write_server_script(dir: &Path) -> PathBuf {
    let path = dir.join("fake_mcp_server.ps1");
    std::fs::write(&path, FAKE_SERVER).expect("write fake server script");
    path
}

fn server_config(script: &Path, helper_pid: &Path, server_pid: &Path) -> McpClientConfig {
    let args: Vec<String> = vec![
        "-NoProfile".to_owned(),
        "-NonInteractive".to_owned(),
        "-ExecutionPolicy".to_owned(),
        "Bypass".to_owned(),
        "-File".to_owned(),
        script.to_string_lossy().into_owned(),
    ];
    McpClientConfig::new(powershell())
        .with_args(args)
        .with_env("CUA_JOB_HELPER_PID_FILE", helper_pid.to_string_lossy())
        .with_env("CUA_JOB_SERVER_PID_FILE", server_pid.to_string_lossy())
        .with_request_timeout(Duration::from_secs(30))
        .with_call_timeout(Duration::from_secs(30))
        .with_shutdown_timeout(Duration::from_secs(5))
}

fn read_pid(path: &Path) -> Option<u32> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse::<u32>().ok())
}

async fn wait_for_pid(path: &Path) -> u32 {
    for _ in 0..300 {
        if let Some(pid) = read_pid(path) {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("pid file {} was never written", path.display());
}

/// Locale-independent-enough liveness check: tasklist CSV prints one line
/// `"image","pid",...` for an existing process and no matching pid otherwise.
fn process_exists(pid: u32) -> bool {
    let output = std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .output()
        .expect("run tasklist");
    let marker = format!(",\"{pid}\",");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|line| line.contains(&marker))
}

async fn wait_until_gone(pid: u32) -> bool {
    for _ in 0..120 {
        if !process_exists(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    false
}

#[tokio::test]
async fn shutdown_reaps_the_mcp_server_and_its_descendant_helper() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = write_server_script(dir.path());
    let helper_pid_path = dir.path().join("helper.pid");
    let server_pid_path = dir.path().join("server.pid");
    let client = McpClient::connect(server_config(&script, &helper_pid_path, &server_pid_path))
        .await
        .expect("connect fake mcp server");
    let helper_pid = wait_for_pid(&helper_pid_path).await;
    let server_pid = wait_for_pid(&server_pid_path).await;
    assert!(
        process_exists(helper_pid),
        "the helper must be alive while the session runs"
    );
    let tools = client.list_tools().await.expect("tools/list");
    assert_eq!(tools.len(), 2);
    let call = client
        .call_tool("echo", Default::default())
        .await
        .expect("echo call");
    assert_eq!(call.text(), "ok");

    client.shutdown().await;
    drop(client);
    assert!(
        wait_until_gone(helper_pid).await,
        "helper {helper_pid} (a grandchild of the test) must die when the Job closes"
    );
    assert!(
        wait_until_gone(server_pid).await,
        "the fake MCP server {server_pid} must be gone after shutdown"
    );
}

#[tokio::test]
async fn cancel_terminates_the_session_and_reaps_the_descendant_helper() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = write_server_script(dir.path());
    let helper_pid_path = dir.path().join("helper.pid");
    let server_pid_path = dir.path().join("server.pid");
    let client = McpClient::connect(server_config(&script, &helper_pid_path, &server_pid_path))
        .await
        .expect("connect fake mcp server");
    let helper_pid = wait_for_pid(&helper_pid_path).await;
    assert!(process_exists(helper_pid));
    client.list_tools().await.expect("tools/list");

    let cancel = CancelHandle::new();
    let call_client = client.clone();
    let call_cancel = cancel.clone();
    let task = tokio::spawn(async move {
        call_client
            .call_tool_cancellable("hang", Default::default(), &call_cancel)
            .await
    });
    tokio::time::sleep(Duration::from_millis(400)).await;
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(15), task)
        .await
        .expect("call task joins after cancel")
        .expect("call task did not panic");
    assert!(outcome.is_err(), "a cancelled call must not report success");
    drop(client);
    assert!(
        wait_until_gone(helper_pid).await,
        "helper {helper_pid} must die when cancellation tears down the session job"
    );
    assert!(wait_until_gone(read_pid(&server_pid_path).expect("server pid")).await);
}

#[tokio::test]
async fn dropping_every_client_handle_also_reaps_the_helper() {
    let dir = tempfile::tempdir().expect("tempdir");
    let script = write_server_script(dir.path());
    let helper_pid_path = dir.path().join("helper.pid");
    let server_pid_path = dir.path().join("server.pid");
    let client = McpClient::connect(server_config(&script, &helper_pid_path, &server_pid_path))
        .await
        .expect("connect fake mcp server");
    let helper_pid = wait_for_pid(&helper_pid_path).await;
    assert!(process_exists(helper_pid));
    client.list_tools().await.expect("tools/list");
    drop(client);
    assert!(
        wait_until_gone(helper_pid).await,
        "helper {helper_pid} must die when the last client handle is dropped"
    );
}
