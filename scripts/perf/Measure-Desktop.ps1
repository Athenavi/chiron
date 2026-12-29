<#
.SYNOPSIS
    Sample cold/warm start, process-tree RSS and process count for one Chiron build.

.DESCRIPTION
    Baseline tool for docs/prd-gpui-kit-rewrite.md section 4.2 and appendix B.

    What it records
      cold_start_ms      - process creation -> first non-zero MainWindowHandle
      warm_start_ms      - second launch right after the first one was closed (-WarmStart)
      rss_mb_median      - median of per-sample sum(WorkingSetSize) over the process tree
      rss_mb_max         - peak of that same sum
      process_count_peak - peak number of processes in the tree
      process_names      - union of process image names seen in the tree

    The process tree is defined as: the target PID, every descendant reached through
    Win32_Process.ParentProcessId, plus every process whose image name matches
    -ProcessName / -IncludeNames. The extra-name match is what pulls in the legacy stack
    (node.exe, python.exe, postgres.exe, redis-server.exe, pageindex) when those are not
    children of the Electron main process.

    Output: one JSON document (UTF-8, no BOM) written to -OutputJson. Copy the numbers
    into reports/perf-<label>-<date>.json - see scripts/perf/Readme.md for the mapping
    and for the metrics this script does NOT cover.

    ENCODING: keep this file pure ASCII. Windows PowerShell 5.1 decodes a BOM-less .ps1
    as CP936; a non-ASCII string literal there swallows its closing quote and breaks the
    whole script (same rule as scripts/projfs_enable.ps1; scripts/check_source_encoding.py
    forbids adding a BOM to work around it).

    LIMITATION (see Readme.md): polling MainWindowHandle cannot see the first painted
    frame. It marks the moment Windows reports a main window handle, which is an upper
    bound on "window exists" and not proof of "first frame is interactive".

.EXAMPLE
    pwsh -File scripts/perf/Measure-Desktop.ps1 -ExePath 'C:\Chiron\Chiron.exe' -Label old `
        -IncludeNames 'Chiron.exe','node.exe','python.exe','postgres.exe','redis-server.exe' `
        -SampleSeconds 15 -OutputJson reports/perf-old-desktop.json

.EXAMPLE
    pwsh -File scripts/perf/Measure-Desktop.ps1 -ExePath ..\..\rust\target\release\chiron-desktop.exe `
        -Label new -WarmStart -SampleSeconds 10
#>

param(
    [string]$ExePath = '',
    [string]$Arguments = '',
    [int]$SampleSeconds = 10,
    [string]$OutputJson = 'reports/perf-desktop.json',
    [ValidateSet('old', 'new')]
    [string]$Label = 'new',
    [string[]]$IncludeNames = @(),
    [string]$ProcessName = '',
    [int]$SampleIntervalMs = 1000,
    [int]$StartupTimeoutSeconds = 120,
    [int]$CloseTimeoutSeconds = 10,
    [int]$PollIntervalMs = 25,
    [switch]$WarmStart,
    [switch]$StopTreeOnExit,
    [switch]$NoClose,
    [string]$AppVersion = '',
    [string]$WorkingDirectory = '',
    [string]$Notes = ''
)

$ErrorActionPreference = 'Stop'

function Stop-WithError {
    param(
        [string]$Message,
        [int]$Code = 2
    )
    [Console]::Error.WriteLine('[perf] ERROR: ' + $Message)
    exit $Code
}

function Get-CimProcessSnapshot {
    # One consistent Win32_Process snapshot. CommandLine is empty for processes owned
    # by another user when this script is not elevated.
    try {
        return @(Get-CimInstance -ClassName Win32_Process -Property ProcessId, ParentProcessId, Name, WorkingSetSize, CommandLine -ErrorAction Stop)
    } catch {
        throw ('Failed to query Win32_Process through CIM: ' + $_.Exception.Message)
    }
}

function Get-ProcessTree {
    <#
    .SYNOPSIS
        Return the rows of the whole process tree rooted at -RootPid.
    .DESCRIPTION
        Descendants are matched through ParentProcessId only (no WMI association classes,
        which are slow and need more privileges). PIDs reused after a process exits can in
        theory attach an unrelated process to the tree; that is why every sample is taken
        from one snapshot instead of diffing several snapshots.
    #>
    param(
        [Parameter(Mandatory = $true)][int]$RootPid,
        [object[]]$Snapshot = $null,
        [string[]]$ExtraNames = @()
    )

    if ($null -eq $Snapshot) { $Snapshot = Get-CimProcessSnapshot }

    $byId = @{}
    $childrenByParent = @{}
    foreach ($row in $Snapshot) {
        $rowPid = [int]$row.ProcessId
        $byId[$rowPid] = $row
        $parentPid = [int]$row.ParentProcessId
        if (-not $childrenByParent.ContainsKey($parentPid)) {
            $childrenByParent[$parentPid] = New-Object System.Collections.ArrayList
        }
        [void]$childrenByParent[$parentPid].Add($rowPid)
    }

    $selected = New-Object 'System.Collections.Generic.HashSet[int]'
    $queue = New-Object System.Collections.Queue
    if ($byId.ContainsKey($RootPid)) {
        [void]$selected.Add($RootPid)
        $queue.Enqueue($RootPid)
    }
    while ($queue.Count -gt 0) {
        $current = [int]$queue.Dequeue()
        if (-not $childrenByParent.ContainsKey($current)) { continue }
        foreach ($childPid in $childrenByParent[$current]) {
            if ($selected.Add([int]$childPid)) {
                $queue.Enqueue([int]$childPid)
            }
        }
    }

    if ($ExtraNames -and $ExtraNames.Count -gt 0) {
        foreach ($row in $Snapshot) {
            $imageName = [string]$row.Name
            foreach ($pattern in $ExtraNames) {
                if ([string]::IsNullOrWhiteSpace($pattern)) { continue }
                if ($imageName -ieq $pattern -or $imageName -ilike $pattern) {
                    [void]$selected.Add([int]$row.ProcessId)
                    break
                }
            }
        }
    }

    $result = New-Object System.Collections.ArrayList
    foreach ($procId in $selected) {
        if ($byId.ContainsKey($procId)) {
            [void]$result.Add($byId[$procId])
        }
    }
    return $result.ToArray()
}

function Measure-ProcessTree {
    <#
    .SYNOPSIS
        Sum the working set of one process tree and enumerate its processes.
    .DESCRIPTION
        WorkingSetSize is the RSS (resident set) figure Windows reports per process; the
        tree sum is the memory number this repo compares against the <=150MB target.
        GPU/driver memory is NOT part of WorkingSetSize and is deliberately excluded
        (PRD 4.5).
    #>
    param(
        [Parameter(Mandatory = $true)][int]$RootPid,
        [string[]]$ExtraNames = @()
    )

    $snapshot = Get-CimProcessSnapshot
    $rows = @(Get-ProcessTree -RootPid $RootPid -Snapshot $snapshot -ExtraNames $ExtraNames)

    $totalBytes = 0.0
    $names = New-Object System.Collections.ArrayList
    $pids = New-Object System.Collections.ArrayList
    foreach ($row in $rows) {
        $workingSet = 0.0
        if ($null -ne $row.WorkingSetSize) { $workingSet = [double]$row.WorkingSetSize }
        $totalBytes += $workingSet
        [void]$names.Add([string]$row.Name)
        [void]$pids.Add([int]$row.ProcessId)
    }

    return [pscustomobject]@{
        rss_mb        = [math]::Round($totalBytes / 1MB, 2)
        process_count = $rows.Count
        process_names = @($names | Sort-Object -Unique)
        pids          = @($pids)
    }
}

function Get-Median {
    param([double[]]$Values)
    if ($null -eq $Values -or $Values.Count -eq 0) { return $null }
    $sorted = @($Values | Sort-Object)
    $count = $sorted.Count
    $middle = [int][math]::Floor($count / 2.0)
    if (($count % 2) -eq 1) {
        return [math]::Round([double]$sorted[$middle], 2)
    }
    $average = ([double]$sorted[$middle - 1] + [double]$sorted[$middle]) / 2.0
    return [math]::Round($average, 2)
}

function Start-TargetProcess {
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [string]$ArgumentList = '',
        [string]$WorkDir = ''
    )
    $startParams = @{
        FilePath = $FilePath
        PassThru = $true
    }
    if (-not [string]::IsNullOrWhiteSpace($ArgumentList)) {
        # A single string is passed through as the raw command line (no array re-quoting).
        $startParams['ArgumentList'] = $ArgumentList
    }
    if (-not [string]::IsNullOrWhiteSpace($WorkDir) -and (Test-Path -LiteralPath $WorkDir)) {
        $startParams['WorkingDirectory'] = $WorkDir
    }
    return Start-Process @startParams
}

function Measure-Startup {
    <#
    .SYNOPSIS
        Start the executable and time the distance to the first main window handle.
    #>
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [string]$ArgumentList = '',
        [string]$WorkDir = '',
        [int]$TimeoutSeconds = 120,
        [int]$PollEveryMs = 25
    )

    $stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
    $process = Start-TargetProcess -FilePath $FilePath -ArgumentList $ArgumentList -WorkDir $WorkDir

    $status = 'timeout'
    $elapsedMs = $null
    $exitCode = $null
    while ($true) {
        try {
            $process.Refresh()
        } catch {
            $stopwatch.Stop()
            $status = 'process_handle_lost'
            $elapsedMs = [math]::Round($stopwatch.Elapsed.TotalMilliseconds, 1)
            break
        }

        if ($process.HasExited) {
            $stopwatch.Stop()
            $status = 'exited_before_window'
            $elapsedMs = [math]::Round($stopwatch.Elapsed.TotalMilliseconds, 1)
            try { $exitCode = $process.ExitCode } catch { $exitCode = $null }
            break
        }

        $handleValue = 0
        try {
            $handleValue = $process.MainWindowHandle.ToInt64()
        } catch {
            $handleValue = 0
        }
        if ($handleValue -ne 0) {
            $stopwatch.Stop()
            $status = 'ok'
            $elapsedMs = [math]::Round($stopwatch.Elapsed.TotalMilliseconds, 1)
            break
        }

        if ($stopwatch.Elapsed.TotalSeconds -ge $TimeoutSeconds) {
            $stopwatch.Stop()
            $status = 'timeout'
            $elapsedMs = $null
            break
        }

        Start-Sleep -Milliseconds $PollEveryMs
    }

    return [pscustomobject]@{
        Process   = $process
        Status    = $status
        ElapsedMs = $elapsedMs
        ExitCode  = $exitCode
    }
}

function Close-TargetProcess {
    <#
    .SYNOPSIS
        Ask the window to close, then fall back to Stop-Process after a grace period.
    #>
    param(
        [System.Diagnostics.Process]$Process,
        [int]$TimeoutSeconds = 10
    )

    if ($null -eq $Process) { return 'no_process' }

    try {
        $Process.Refresh()
    } catch {
        return 'process_handle_lost'
    }
    if ($Process.HasExited) { return 'already_exited' }

    try {
        $null = $Process.CloseMainWindow()
    } catch {
        Write-Warning ('CloseMainWindow failed: ' + $_.Exception.Message)
    }
    try {
        if ($Process.WaitForExit($TimeoutSeconds * 1000)) { return 'close_main_window' }
    } catch {
        Write-Warning ('WaitForExit after CloseMainWindow failed: ' + $_.Exception.Message)
    }

    try {
        Stop-Process -Id $Process.Id -Force -ErrorAction Stop
        $null = $Process.WaitForExit(5000)
        return 'stop_process'
    } catch {
        Write-Warning ('Stop-Process failed: ' + $_.Exception.Message)
        return 'stop_process_failed'
    }
}

function Write-JsonFile {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Json
    )
    $full = $Path
    if (-not [System.IO.Path]::IsPathRooted($full)) {
        $full = Join-Path (Get-Location).Path $full
    }
    $parent = Split-Path -Parent $full
    if (-not [string]::IsNullOrWhiteSpace($parent) -and -not (Test-Path -LiteralPath $parent)) {
        $null = New-Item -ItemType Directory -Path $parent -Force
    }
    # UTF8Encoding($false) writes without BOM; Set-Content -Encoding UTF8 adds one on 5.1.
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($full, $Json, $utf8NoBom)
    return $full
}

# --- main ---------------------------------------------------------------------------

if ([string]::IsNullOrWhiteSpace($ExePath)) {
    Stop-WithError 'ExePath is required. Usage: pwsh -File scripts/perf/Measure-Desktop.ps1 -ExePath <exe> -Label old|new'
}
if (-not (Test-Path -LiteralPath $ExePath)) {
    Stop-WithError ('ExePath not found: ' + $ExePath)
}
if ($SampleSeconds -lt 0) { Stop-WithError '-SampleSeconds must be >= 0' }
if ($SampleIntervalMs -lt 50) { Stop-WithError '-SampleIntervalMs must be >= 50' }
if ($StartupTimeoutSeconds -lt 1) { Stop-WithError '-StartupTimeoutSeconds must be >= 1' }

$resolvedExe = (Resolve-Path -LiteralPath $ExePath).Path
$workDir = $WorkingDirectory
if ([string]::IsNullOrWhiteSpace($workDir)) {
    $workDir = Split-Path -Parent $resolvedExe
}

$extraNames = New-Object System.Collections.ArrayList
if (-not [string]::IsNullOrWhiteSpace($ProcessName)) { [void]$extraNames.Add($ProcessName.Trim()) }
foreach ($name in $IncludeNames) {
    if (-not [string]::IsNullOrWhiteSpace($name)) { [void]$extraNames.Add($name.Trim()) }
}
$extraNames = @($extraNames | Select-Object -Unique)

Write-Host ('[perf] label={0} exe={1} args="{2}"' -f $Label, $resolvedExe, $Arguments)
if ($extraNames.Count -gt 0) {
    Write-Host ('[perf] extra process names in tree: {0}' -f ($extraNames -join ', '))
}

$samples = New-Object System.Collections.ArrayList
$sawNames = New-Object 'System.Collections.Generic.HashSet[string]'
$sawNamesLower = New-Object 'System.Collections.Generic.HashSet[string]'
$sawPids = New-Object 'System.Collections.Generic.HashSet[int]'
$coldStatus = 'not_started'
$coldMs = $null
$coldExitCode = $null
$shutdownMode = 'no_close'
$extraStopped = 0
$target = $null

try {
    $startup = Measure-Startup -FilePath $resolvedExe -ArgumentList $Arguments -WorkDir $workDir `
        -TimeoutSeconds $StartupTimeoutSeconds -PollEveryMs $PollIntervalMs
    $target = $startup.Process
    $coldStatus = $startup.Status
    $coldMs = $startup.ElapsedMs
    $coldExitCode = $startup.ExitCode
    Write-Host ('[perf] cold start: status={0} elapsed_ms={1}' -f $coldStatus, $coldMs)

    if ($coldStatus -eq 'ok' -and $SampleSeconds -gt 0) {
        $maxSamples = [int][math]::Ceiling(($SampleSeconds * 1000.0) / [double]$SampleIntervalMs)
        if ($maxSamples -lt 1) { $maxSamples = 1 }
        $clock = [System.Diagnostics.Stopwatch]::StartNew()
        for ($index = 0; $index -lt $maxSamples; $index++) {
            if ($null -ne $target) {
                try { $target.Refresh() } catch { }
                if ($target.HasExited) {
                    Write-Warning ('target exited during sampling after {0} samples' -f $samples.Count)
                    break
                }
            }
            try {
                $tree = Measure-ProcessTree -RootPid $target.Id -ExtraNames $extraNames
            } catch {
                Write-Warning ('RSS sample {0} failed: {1}' -f ($index + 1), $_.Exception.Message)
                if ($index -lt ($maxSamples - 1)) { Start-Sleep -Milliseconds $SampleIntervalMs }
                continue
            }
            foreach ($samplePid in $tree.pids) { [void]$sawPids.Add([int]$samplePid) }
            foreach ($sampleName in $tree.process_names) {
                [void]$sawNames.Add([string]$sampleName)
                [void]$sawNamesLower.Add(([string]$sampleName).ToLowerInvariant())
            }
            [void]$samples.Add([pscustomobject]@{
                t_ms          = [math]::Round($clock.Elapsed.TotalMilliseconds, 1)
                rss_mb        = $tree.rss_mb
                process_count = $tree.process_count
                process_names = @($tree.process_names)
            })
            if ($index -lt ($maxSamples - 1)) { Start-Sleep -Milliseconds $SampleIntervalMs }
        }
        $clock.Stop()
        Write-Host ('[perf] collected {0} RSS samples' -f $samples.Count)
    }

    if (-not $NoClose) {
        if ($null -eq $target) {
            $shutdownMode = 'no_process'
        } else {
            $shutdownMode = Close-TargetProcess -Process $target -TimeoutSeconds $CloseTimeoutSeconds
        }
        Write-Host ('[perf] shutdown: {0}' -f $shutdownMode)
    }
} catch {
    Stop-WithError ('desktop measurement failed: ' + $_.Exception.Message + ' | ' + $_.ScriptStackTrace) 1
}

if ($StopTreeOnExit -and $sawPids.Count -gt 0) {
    foreach ($trackedPid in $sawPids) {
        if ($trackedPid -eq $PID) { continue }
        try {
            $live = Get-Process -Id $trackedPid -ErrorAction SilentlyContinue
            if ($null -eq $live) { continue }
            $imageName = ($live.ProcessName + '.exe').ToLowerInvariant()
            if ($sawNamesLower.Contains($imageName)) {
                Stop-Process -Id $trackedPid -Force -ErrorAction SilentlyContinue
                $extraStopped++
            }
        } catch {
            Write-Warning ('could not stop leftover pid {0}: {1}' -f $trackedPid, $_.Exception.Message)
        }
    }
    if ($extraStopped -gt 0) {
        Write-Host ('[perf] stopped {0} leftover process(es) from the sampled tree' -f $extraStopped)
    }
}

$warmMs = $null
$warmStatus = 'skipped'
if ($WarmStart) {
    if ($NoClose) {
        $warmStatus = 'skipped_no_close'
    } else {
        Write-Host '[perf] warm start: relaunching immediately after shutdown'
        Start-Sleep -Milliseconds 500
        try {
            $warmStartup = Measure-Startup -FilePath $resolvedExe -ArgumentList $Arguments -WorkDir $workDir `
                -TimeoutSeconds $StartupTimeoutSeconds -PollEveryMs $PollIntervalMs
            $warmMs = $warmStartup.ElapsedMs
            $warmStatus = $warmStartup.Status
            if ($null -ne $warmStartup.Process) {
                $null = Close-TargetProcess -Process $warmStartup.Process -TimeoutSeconds $CloseTimeoutSeconds
            }
        } catch {
            $warmStatus = 'error'
            Write-Warning ('warm start measurement failed: ' + $_.Exception.Message)
        }
        Write-Host ('[perf] warm start: status={0} elapsed_ms={1}' -f $warmStatus, $warmMs)
    }
}

$rssValues = @($samples | ForEach-Object { [double]$_.rss_mb })
$countValues = @($samples | ForEach-Object { [int]$_.process_count })
$rssMedian = Get-Median -Values ([double[]]$rssValues)
$rssMax = $null
$countPeak = $null
if ($rssValues.Count -gt 0) {
    $rssMax = [math]::Round([double]($rssValues | Measure-Object -Maximum).Maximum, 2)
    $countPeak = [int]($countValues | Measure-Object -Maximum).Maximum
}

$sampleArray = @($samples.ToArray())

$report = [ordered]@{
    tool                      = 'scripts/perf/Measure-Desktop.ps1'
    schema_version            = 1
    label                     = $Label
    generated_at              = (Get-Date).ToString('yyyy-MM-ddTHH:mm:ssK')
    host                      = $env:COMPUTERNAME
    user                      = $env:USERNAME
    os                        = [System.Environment]::OSVersion.VersionString
    ps_version                = $PSVersionTable.PSVersion.ToString()
    exe_path                  = $resolvedExe
    arguments                 = $Arguments
    app_version               = $AppVersion
    startup_method            = 'main_window_handle'
    startup_timeout_seconds   = $StartupTimeoutSeconds
    sample_seconds            = $SampleSeconds
    sample_interval_ms        = $SampleIntervalMs
    sample_count              = $samples.Count
    cold_start_ms             = $coldMs
    cold_start_status         = $coldStatus
    cold_start_exit_code      = $coldExitCode
    warm_start_ms             = $warmMs
    warm_start_status         = $warmStatus
    rss_mb_median             = $rssMedian
    rss_mb_max                = $rssMax
    process_count_peak        = $countPeak
    process_names             = @($sawNames | Sort-Object -Unique)
    include_names             = @($extraNames)
    shutdown_mode             = $shutdownMode
    extra_processes_stopped   = $extraStopped
    samples                   = $sampleArray
    notes                     = $Notes
    limitations               = @(
        'cold_start_ms ends at the first non-zero MainWindowHandle, not at the first painted frame',
        'process tree = Win32_Process descendants + image names listed in include_names',
        'WorkingSetSize excludes GPU/driver memory (PRD 4.5)',
        'warm_start_ms relaunches the process; single-instance hand-off to an already running window is not measured here'
    )
}

$json = $report | ConvertTo-Json -Depth 6
$writtenTo = Write-JsonFile -Path $OutputJson -Json $json

Write-Host ('[perf] wrote {0}' -f $writtenTo)
Write-Host ('[perf] cold_start_ms={0} warm_start_ms={1} rss_mb_median={2} rss_mb_max={3} process_count_peak={4}' -f $coldMs, $warmMs, $rssMedian, $rssMax, $countPeak)

if ($coldStatus -ne 'ok') {
    [Console]::Error.WriteLine(('[perf] WARNING: cold start status is {0}; JSON was still written (status field explains why)' -f $coldStatus))
    exit 1
}
exit 0
