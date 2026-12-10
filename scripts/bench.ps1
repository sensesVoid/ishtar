<#
.SYNOPSIS
    EXT-06 performance benchmark: seeded list/create latency percentiles.

.DESCRIPTION
    Seeds a deterministic dataset through the public API (one project,
    one agent, N tasks named from -Seed), warms up, then measures:

      - list:   GET  /api/v1/tasks
      - create: POST /api/v1/tasks (unique objective per sample)

    and reports p50/p95 per operation. Exits non-zero when any p95
    exceeds -ThresholdP95Ms (default 100 ms, the EXT-06 NFR target for
    API list/create on the local dataset), when any measured request
    fails, or when seeding fails.

    Point it at a SCRATCH instance only (its own database/data dir):
    seeding creates real rows. Timings include PowerShell HTTP
    overhead; treat absolute numbers as this-machine measurements,
    not publishable claims without the recorded dataset.

.PARAMETER BaseUrl
    API origin, e.g. http://127.0.0.1:3001. Trailing slash is trimmed.

.PARAMETER Token
    Bearer token. Defaults to $env:ISHTAR_AUTH_TOKEN. Never printed.

.PARAMETER Samples
    Measured requests per operation.

.PARAMETER Warmup
    Unmeasured requests per operation before measuring.

.PARAMETER SeedCount
    Deterministic tasks created during seeding.

.PARAMETER ThresholdP95Ms
    Regression threshold for p95 (exit non-zero above it).

.PARAMETER Seed
    Deterministic name prefix for seeded rows.

.PARAMETER SkipSeed
    Reuse an existing dataset (requires -AgentId/-ProjectId or the
    list-only path still seeds nothing).

.EXAMPLE
    ./scripts/bench.ps1 -BaseUrl http://127.0.0.1:3001 -Samples 50

.EXAMPLE
    ./scripts/bench.ps1 -ThresholdP95Ms 0 -Samples 5   # must exit non-zero
#>

[CmdletBinding()]
param(
    [string]$BaseUrl = 'http://127.0.0.1:3001',
    [string]$Token = $env:ISHTAR_AUTH_TOKEN,
    [int]$Samples = 50,
    [int]$Warmup = 5,
    [int]$SeedCount = 20,
    [double]$ThresholdP95Ms = 100,
    [string]$Seed = 'ext06-bench',
    [switch]$SkipSeed
)

$ErrorActionPreference = 'Stop'
$BaseUrl = $BaseUrl.TrimEnd('/')

if ([string]::IsNullOrWhiteSpace($Token)) {
    throw 'No bearer token: pass -Token or set ISHTAR_AUTH_TOKEN.'
}
$headers = @{ Authorization = "Bearer $Token"; Accept = 'application/json' }

function Invoke-Timed {
    param(
        [string]$Method,
        [string]$Uri,
        [object]$Body
    )
    $stopwatch = [System.Diagnostics.Stopwatch]::StartNew()
    try {
        $params = @{
            Method        = $Method
            Uri           = $Uri
            Headers       = $headers
            UseBasicParsing = $true
            TimeoutSec    = 30
        }
        if ($null -ne $Body) {
            $params['Body'] = ($Body | ConvertTo-Json -Depth 6 -Compress)
            $params['ContentType'] = 'application/json'
        }
        $response = Invoke-WebRequest @params
        $stopwatch.Stop()
        $parsed = $null
        if (-not [string]::IsNullOrWhiteSpace($response.Content)) {
            try { $parsed = $response.Content | ConvertFrom-Json } catch { $parsed = $null }
        }
        return @{ Ms = $stopwatch.Elapsed.TotalMilliseconds; Status = [int]$response.StatusCode; Body = $parsed }
    }
    catch {
        $stopwatch.Stop()
        $status = 0
        if ($_.Exception.Response -and $_.Exception.Response.StatusCode) {
            $status = [int]$_.Exception.Response.StatusCode
        }
        return @{ Ms = $stopwatch.Elapsed.TotalMilliseconds; Status = $status; Body = $null }
    }
}

function Get-Percentile {
    param([double[]]$Values, [double]$Percent)
    if ($Values.Count -eq 0) { return [double]::NaN }
    $sorted = @($Values | Sort-Object)
    $index = [int][Math]::Ceiling(($Percent / 100.0) * $sorted.Count) - 1
    if ($index -lt 0) { $index = 0 }
    if ($index -ge $sorted.Count) { $index = $sorted.Count - 1 }
    return [double]$sorted[$index]
}

function Invoke-Seed {
    $project = Invoke-Timed -Method POST -Uri "$BaseUrl/api/v1/projects" -Body @{
        name = $Seed; description = 'EXT-06 deterministic benchmark seed'; instructions = ''
    }
    if ($project.Status -ne 201) { throw "seed project failed with status $($project.Status)" }
    $agent = Invoke-Timed -Method POST -Uri "$BaseUrl/api/v1/agents" -Body @{
        name = "$Seed-agent"; instructions = 'Deterministic benchmark agent.'
    }
    if ($agent.Status -ne 201) { throw "seed agent failed with status $($agent.Status)" }
    $projectId = $project.Body.id
    $agentId = $agent.Body.id
    for ($i = 0; $i -lt $SeedCount; $i++) {
        $task = Invoke-Timed -Method POST -Uri "$BaseUrl/api/v1/tasks" -Body @{
            agent_id = $agentId; project_id = $projectId; objective = "$Seed task $i"
        }
        if ($task.Status -ne 202) { throw "seed task $i failed with status $($task.Status)" }
    }
    return @{ ProjectId = $projectId; AgentId = $agentId }
}

$seeded = $null
if (-not $SkipSeed) {
    $seeded = Invoke-Seed
    Write-Host "Seeded project $($seeded.ProjectId), agent $($seeded.AgentId), $SeedCount tasks."
}

function Measure-Operation {
    param([string]$Name, [scriptblock]$Once)
    for ($i = 0; $i -lt $Warmup; $i++) { $null = & $Once $i }
    # NB: named $latencies, not $samples — PowerShell variables are
    # case-insensitive and $Samples is the script parameter.
    $latencies = @()
    $failures = 0
    for ($i = 0; $i -lt $Samples; $i++) {
        $result = & $Once ($Warmup + $i)
        if ($result.Status -lt 200 -or $result.Status -ge 300) { $failures++ }
        $latencies += [double]$result.Ms
    }
    $p50 = Get-Percentile $latencies 50
    $p95 = Get-Percentile $latencies 95
    Write-Host ("{0,-8} n={1,-4} p50={2:F2}ms p95={3:F2}ms failures={4}" -f $Name, $latencies.Count, $p50, $p95, $failures)
    return @{ Name = $Name; P50 = $p50; P95 = $p95; Failures = $failures }
}

$results = @()
$results += Measure-Operation -Name 'list' -Once {
    param($i)
    Invoke-Timed -Method GET -Uri "$BaseUrl/api/v1/tasks" -Body $null
}
if ($seeded) {
    $results += Measure-Operation -Name 'create' -Once {
        param($i)
        Invoke-Timed -Method POST -Uri "$BaseUrl/api/v1/tasks" -Body @{
            agent_id = $seeded.AgentId; project_id = $seeded.ProjectId
            objective = "$Seed bench sample $i"
        }
    }
}

$regressed = $false
foreach ($result in $results) {
    if ($result.Failures -gt 0) { $regressed = $true }
    if ($result.P95 -gt $ThresholdP95Ms) { $regressed = $true }
}
Write-Host ("threshold p95 <= {0}ms : {1}" -f $ThresholdP95Ms, (-not $regressed))
if ($regressed) {
    exit 1
}
exit 0
