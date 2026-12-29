<#
.SYNOPSIS
    Loopback HTTP load sampler for a Chiron gateway (throughput, latency percentiles, errors).

.DESCRIPTION
    Baseline tool for docs/prd-gpui-kit-rewrite.md section 4.2 "gateway" rows:
    throughput (gateway_rps) and P99 latency (gateway_p99_ms) on one machine, over loopback.
    Nothing leaves the host: the default target is http://127.0.0.1:8000/healthz.

    Implementation notes
      * Concurrency is done with a RunspacePool of worker runspaces. Each worker owns one
        HttpClient with a keep-alive handler and loops until a shared UTC deadline.
        ForEach-Object -Parallel is PowerShell 7 only, so it is NOT used here; this script
        must run on Windows PowerShell 5.1 as well.
      * Workers return one line of text: "ok=<n>;errors=<n>;lat=<ms>,<ms>,...".
        Latency samples are formatted with InvariantCulture so that a comma-decimal
        locale cannot corrupt the field separator.
      * Percentiles use nearest-rank on the merged sorted sample set, the same formula as
        scripts/perf/bench_http.py. Change both or the old/new comparison is invalid.
      * Worker output is PowerShell-bound, so a single worker tops out around a few
        thousand requests/second. Use bench_http.py (Python stdlib) or oha/wrk when the
        target is >=50k RPS; this script exists for hosts that only have PowerShell.

    Output: one JSON document (UTF-8, no BOM) at -OutputJson.

    ENCODING: keep this file pure ASCII (Windows PowerShell 5.1 decodes a BOM-less .ps1
    as CP936 and a non-ASCII string literal there swallows its closing quote).

.EXAMPLE
    pwsh -File scripts/perf/Measure-Gateway.ps1 -BaseUrl http://127.0.0.1:8000 -Path /healthz `
        -DurationSeconds 20 -Concurrency 64 -Label new -OutputJson reports/perf-new-gateway.json

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\perf\Measure-Gateway.ps1 -Concurrency 16
#>

param(
    [string]$BaseUrl = 'http://127.0.0.1:8000',
    [string]$Path = '/healthz',
    [ValidateSet('GET', 'HEAD', 'POST')]
    [string]$Method = 'GET',
    [int]$DurationSeconds = 10,
    [int]$WarmupSeconds = 0,
    [int]$Concurrency = 32,
    [int]$TimeoutSeconds = 5,
    [double]$MaxErrorRate = 0.01,
    [string]$OutputJson = 'reports/perf-gateway.json',
    [ValidateSet('old', 'new')]
    [string]$Label = 'new',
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

function Get-PercentileOfSorted {
    <#
    .SYNOPSIS
        Nearest-rank percentile over an already ascending array.
    #>
    param(
        [double[]]$Sorted,
        [double]$Percent
    )
    if ($null -eq $Sorted -or $Sorted.Count -eq 0) { return 0.0 }
    $index = [int][math]::Ceiling(($Percent / 100.0) * $Sorted.Count) - 1
    if ($index -lt 0) { $index = 0 }
    if ($index -gt ($Sorted.Count - 1)) { $index = $Sorted.Count - 1 }
    return [math]::Round([double]$Sorted[$index], 3)
}

function Write-JsonFile {
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [Parameter(Mandatory = $true)][string]$Json
    )
    $full = $FilePath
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

# The worker body is handed to every runspace. Single-quoted here-string: no interpolation.
$workerScript = @'
param(
    [string]$TargetUrl,
    [string]$HttpMethod = 'GET',
    [int]$TimeoutMs = 5000,
    [long]$DeadlineTicks = 0,
    [int]$WarmupMs = 0
)

$ok = 0
$errors = 0
$latencies = New-Object System.Collections.ArrayList

try {
    Add-Type -AssemblyName System.Net.Http -ErrorAction Stop
    $handler = New-Object System.Net.Http.HttpClientHandler
    $handler.UseProxy = $false
    try { $handler.MaxConnectionsPerServer = 1024 } catch { }
    $client = New-Object System.Net.Http.HttpClient -ArgumentList $handler
    $client.Timeout = [TimeSpan]::FromMilliseconds($TimeoutMs)

    $deadlineUtc = New-Object System.DateTime -ArgumentList $DeadlineTicks, ([System.DateTimeKind]::Utc)
    $warmupEndUtc = [System.DateTime]::UtcNow.AddMilliseconds($WarmupMs)
    $methodObject = New-Object System.Net.Http.HttpMethod -ArgumentList $HttpMethod

    while ([System.DateTime]::UtcNow -lt $deadlineUtc) {
        $request = New-Object System.Net.Http.HttpRequestMessage -ArgumentList $methodObject, $TargetUrl
        $startedUtc = [System.DateTime]::UtcNow
        $stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
        try {
            # PowerShell cannot call C# extension methods, so no GetAwaiter(): wait on the
            # task explicitly and read .Result only once the task is completed.
            $sendTask = $client.SendAsync($request)
            $completed = $sendTask.Wait($TimeoutMs)
            if (-not $completed) { throw 'request timed out' }
            $response = $sendTask.Result
            $stopwatch.Stop()
            $elapsedMs = $stopwatch.Elapsed.TotalMilliseconds
            if ($null -ne $response.Content) {
                $readTask = $response.Content.ReadAsByteArrayAsync()
                $null = $readTask.Wait($TimeoutMs)
            }
            $statusCode = [int]$response.StatusCode
            $response.Dispose()
            if ($statusCode -ge 200 -and $statusCode -lt 300) { $ok = $ok + 1 } else { $errors = $errors + 1 }
            if ($startedUtc -ge $warmupEndUtc) {
                [void]$latencies.Add($elapsedMs.ToString('F3', [System.Globalization.CultureInfo]::InvariantCulture))
            }
        } catch {
            $stopwatch.Stop()
            $errors = $errors + 1
        } finally {
            $request.Dispose()
        }
    }

    $client.Dispose()
    $handler.Dispose()
} catch {
    $errors = $errors + 1
    Write-Output ('fatal=' + $_.Exception.Message)
}

Write-Output ('ok={0};errors={1};lat={2}' -f $ok, $errors, ($latencies.ToArray() -join ','))
'@

# --- main ---------------------------------------------------------------------------

if ([string]::IsNullOrWhiteSpace($BaseUrl)) { Stop-WithError '-BaseUrl is required, e.g. http://127.0.0.1:8000' }
if ($Concurrency -lt 1) { Stop-WithError '-Concurrency must be >= 1' }
if ($Concurrency -gt 128) { Stop-WithError '-Concurrency above 128 is not supported by this script (use bench_http.py)' }
if ($DurationSeconds -lt 1) { Stop-WithError '-DurationSeconds must be >= 1' }
if ($WarmupSeconds -lt 0) { Stop-WithError '-WarmupSeconds must be >= 0' }
if ($TimeoutSeconds -lt 1) { Stop-WithError '-TimeoutSeconds must be >= 1' }

$origin = $BaseUrl.TrimEnd('/')
if (-not ($origin.StartsWith('http://') -or $origin.StartsWith('https://'))) {
    Stop-WithError ('-BaseUrl must start with http:// or https://, got: ' + $BaseUrl)
}
$requestPath = $Path
if (-not $requestPath.StartsWith('/')) { $requestPath = '/' + $requestPath }
$targetUrl = $origin + $requestPath

Write-Host ('[perf] label={0} url={1} method={2} concurrency={3} duration={4}s warmup={5}s' -f $Label, $targetUrl, $Method, $Concurrency, $DurationSeconds, $WarmupSeconds)

$timeoutMs = $TimeoutSeconds * 1000
$warmupMs = $WarmupSeconds * 1000
$deadlineUtc = [System.DateTime]::UtcNow.AddSeconds([double]$WarmupSeconds + [double]$DurationSeconds)
$deadlineTicks = $deadlineUtc.Ticks

$pool = $null
$jobs = New-Object System.Collections.ArrayList
$totalWatch = [System.Diagnostics.Stopwatch]::StartNew()

try {
    $iss = [System.Management.Automation.Runspaces.InitialSessionState]::CreateDefault()
    $pool = [System.Management.Automation.Runspaces.RunspaceFactory]::CreateRunspacePool(1, $Concurrency, $iss, $Host)
    $pool.Open()

    for ($i = 0; $i -lt $Concurrency; $i++) {
        $shell = [System.Management.Automation.PowerShell]::Create()
        $shell.RunspacePool = $pool
        [void]$shell.AddScript($workerScript)
        [void]$shell.AddArgument($targetUrl)
        [void]$shell.AddArgument($Method)
        [void]$shell.AddArgument($timeoutMs)
        [void]$shell.AddArgument($deadlineTicks)
        [void]$shell.AddArgument($warmupMs)
        $handle = $shell.BeginInvoke()
        [void]$jobs.Add([pscustomobject]@{ Shell = $shell; Handle = $handle })
    }
} catch {
    if ($null -ne $pool) {
        try { $pool.Close() } catch { }
        try { $pool.Dispose() } catch { }
    }
    Stop-WithError ('failed to start worker runspaces: ' + $_.Exception.Message) 2
}

$allLatencies = New-Object System.Collections.ArrayList
$okTotal = 0
$errorTotal = 0
$workerErrors = 0

foreach ($job in $jobs) {
    $resultLine = $null
    try {
        $output = $job.Shell.EndInvoke($job.Handle)
    } catch {
        $workerErrors = $workerErrors + 1
        Write-Warning ('worker did not return a result: ' + $_.Exception.Message)
        $job.Shell.Dispose()
        continue
    }

    foreach ($item in $output) {
        $text = [string]$item
        if ($text -like 'fatal=*') {
            $workerErrors = $workerErrors + 1
            Write-Warning ('worker fatal: ' + $text)
        } elseif ($text -like 'ok=*') {
            $resultLine = $text
        }
    }

    if ($null -ne $resultLine) {
        foreach ($part in ($resultLine -split ';')) {
            $pair = $part -split '=', 2
            if ($pair.Count -ne 2) { continue }
            $key = $pair[0].Trim()
            $value = $pair[1].Trim()
            if ($key -eq 'ok') {
                $okTotal = $okTotal + [int]$value
            } elseif ($key -eq 'errors') {
                $errorTotal = $errorTotal + [int]$value
            } elseif ($key -eq 'lat' -and $value.Length -gt 0) {
                foreach ($token in ($value -split ',')) {
                    if ($token.Length -eq 0) { continue }
                    $parsed = 0.0
                    $parsedOk = [double]::TryParse($token, [System.Globalization.NumberStyles]::Float, [System.Globalization.CultureInfo]::InvariantCulture, [ref]$parsed)
                    if ($parsedOk) { [void]$allLatencies.Add($parsed) }
                }
            }
        }
    }

    $job.Shell.Dispose()
}

$totalWatch.Stop()
if ($null -ne $pool) {
    try { $pool.Close() } catch { }
    try { $pool.Dispose() } catch { }
}

$elapsedSeconds = $totalWatch.Elapsed.TotalSeconds
if ($elapsedSeconds -lt 0.001) { $elapsedSeconds = 0.001 }

$requestsTotal = $okTotal + $errorTotal
$sortedLatencies = @($allLatencies | Sort-Object)
$sampleCount = $sortedLatencies.Count
$latencyMax = 0.0
$latencyMean = 0.0
if ($sampleCount -gt 0) {
    $latencyMax = [math]::Round([double]$sortedLatencies[$sampleCount - 1], 3)
    $sum = 0.0
    foreach ($value in $sortedLatencies) { $sum = $sum + [double]$value }
    $latencyMean = [math]::Round($sum / $sampleCount, 3)
}

$rps = [math]::Round($okTotal / $elapsedSeconds, 1)
$errorRate = 0.0
if ($requestsTotal -gt 0) { $errorRate = [math]::Round($errorTotal / $requestsTotal, 6) }

$sortedDoubles = [double[]]$sortedLatencies
$p50 = Get-PercentileOfSorted -Sorted $sortedDoubles -Percent 50
$p95 = Get-PercentileOfSorted -Sorted $sortedDoubles -Percent 95
$p99 = Get-PercentileOfSorted -Sorted $sortedDoubles -Percent 99

$report = [ordered]@{
    tool              = 'scripts/perf/Measure-Gateway.ps1'
    implementation    = 'powershell-runspace'
    schema_version    = 1
    label             = $Label
    generated_at      = (Get-Date).ToString('yyyy-MM-ddTHH:mm:ssK')
    host              = $env:COMPUTERNAME
    user              = $env:USERNAME
    os                = [System.Environment]::OSVersion.VersionString
    ps_version        = $PSVersionTable.PSVersion.ToString()
    base_url          = $BaseUrl
    path              = $Path
    method            = $Method
    target_url        = $targetUrl
    concurrency       = $Concurrency
    duration_seconds  = $DurationSeconds
    warmup_seconds    = $WarmupSeconds
    timeout_seconds   = $TimeoutSeconds
    elapsed_seconds   = [math]::Round($elapsedSeconds, 3)
    requests_total    = $requestsTotal
    success_count     = $okTotal
    error_count       = $errorTotal
    error_rate        = $errorRate
    worker_errors     = $workerErrors
    rps               = $rps
    latency_ms        = [ordered]@{
        samples = $sampleCount
        p50     = $p50
        p95     = $p95
        p99     = $p99
        max     = $latencyMax
        mean    = $latencyMean
    }
    notes             = $Notes
    limitations       = @(
        'each worker runspace has PowerShell pipeline overhead; per-worker throughput tops out around a few thousand rps',
        'latency is measured client side around one keep-alive request including body read',
        'percentiles use nearest-rank on the merged sample set (same formula as bench_http.py)',
        'warmup requests count in success/error totals but not in latency samples',
        'upstream LLM/API time is out of scope (PRD 4.5)'
    )
}

$json = $report | ConvertTo-Json -Depth 6
$writtenTo = Write-JsonFile -FilePath $OutputJson -Json $json

Write-Host ('[perf] requests={0} ok={1} err={2} rps={3} p50={4}ms p95={5}ms p99={6}ms elapsed={7}s' -f $requestsTotal, $okTotal, $errorTotal, $rps, $p50, $p95, $p99, [math]::Round($elapsedSeconds, 3))
Write-Host ('[perf] wrote {0}' -f $writtenTo)

if ($okTotal -eq 0) {
    [Console]::Error.WriteLine(('[perf] ERROR: no successful request - is the gateway running at {0}?' -f $BaseUrl))
    exit 2
}
if ($errorRate -gt $MaxErrorRate) {
    [Console]::Error.WriteLine(('[perf] ERROR: error rate {0} is above -MaxErrorRate {1}' -f $errorRate, $MaxErrorRate))
    exit 1
}
exit 0
