<#
.SYNOPSIS
    Run the ISHTAR Phase 0 gate demo end-to-end.

.DESCRIPTION
    Starts a private API instance, then asserts the Phase 0 exit criteria:
      1. Health and readiness report ok.
      2. Auth is enforced (missing token -> 401, wrong token -> 401).
      3. A project created through the API is delivered live over SSE.
      4. The project is listed.
      5. `GET /api/v1/events?after=0` replays the `project.created` event.
      6. After restarting the API, the project and its event are still present.

    The script owns the API lifecycle (it starts and stops the server itself),
    so it must be run without `dev.ps1` holding port 3001. It exits non-zero if
    any check fails.

.EXAMPLE
    ./scripts/gate-phase-0.ps1
#>

[CmdletBinding()]
param(
    [int]$ApiPort = 3001,
    [int]$HealthTimeoutSec = 90
)

$ErrorActionPreference = 'Stop'

# Windows PowerShell 5.1 does not load System.Net.Http by default; HttpClient
# lives there. Load it once for the process (jobs load it themselves).
try { Add-Type -AssemblyName System.Net.Http -ErrorAction Stop } catch { }

$repoRoot = Split-Path -Parent $PSScriptRoot
$envFile = Join-Path $repoRoot '.env'
$serverExe = Join-Path $repoRoot 'target/debug/ishtar-server.exe'
$baseUrl = "http://127.0.0.1:$ApiPort"

$script:Failures = 0
$script:Checks = 0

function Assert-True {
    param(
        [bool]$Condition,
        [string]$Name,
        [string]$Detail = ''
    )
    $script:Checks++
    if ($Condition) {
        Write-Host "PASS  $Name" -ForegroundColor Green
    }
    else {
        $script:Failures++
        $suffix = if ($Detail) { "  ($Detail)" } else { '' }
        Write-Host "FAIL  $Name$suffix" -ForegroundColor Red
    }
}

function Test-Port {
    param([int]$Port, [int]$TimeoutMs = 1000)
    $client = New-Object System.Net.Sockets.TcpClient
    try {
        $iar = $client.BeginConnect('127.0.0.1', $Port, $null, $null)
        $ok = $iar.AsyncWaitHandle.WaitOne($TimeoutMs)
        if ($ok) { $client.EndConnect($iar) }
        return $ok
    }
    catch {
        return $false
    }
    finally {
        $client.Close()
    }
}

function Invoke-Api {
    param(
        [string]$Method = 'GET',
        [string]$Path,
        [string]$Token,
        [string]$Body,
        [int]$TimeoutSec = 15
    )
    $client = New-Object System.Net.Http.HttpClient
    $client.Timeout = [TimeSpan]::FromSeconds($TimeoutSec)
    try {
        $url = "$baseUrl/api/v1$Path"
        $req = New-Object System.Net.Http.HttpRequestMessage ([System.Net.Http.HttpMethod]::new($Method)), $url
        if ($Token) {
            $req.Headers.Authorization = New-Object System.Net.Http.Headers.AuthenticationHeaderValue('Bearer', $Token)
        }
        if ($Body) {
            $req.Content = New-Object System.Net.Http.StringContent($Body, [System.Text.Encoding]::UTF8, 'application/json')
        }
        $resp = $client.SendAsync($req).GetAwaiter().GetResult()
        $text = $resp.Content.ReadAsStringAsync().GetAwaiter().GetResult()
        $json = $null
        if ($text) {
            try { $json = $text | ConvertFrom-Json } catch { $json = $null }
        }
        return [pscustomobject]@{ Status = [int]$resp.StatusCode; Body = $text; Json = $json }
    }
    finally {
        $client.Dispose()
    }
}

# Collect SSE frames for a bounded window. Runs in a job so a blocking read can
# never hang the gate; the job is always stopped afterwards.
function Start-SseCollector {
    param([string]$Path, [string]$Token, [int]$CollectMs = 5000)
    return Start-Job -ScriptBlock {
        param($BaseUrl, $Path, $Token, $CollectMs)
        try { Add-Type -AssemblyName System.Net.Http -ErrorAction Stop } catch { }
        $events = New-Object System.Collections.ArrayList
        $client = New-Object System.Net.Http.HttpClient
        $client.Timeout = [System.Threading.Timeout]::InfiniteTimeSpan
        try {
            $url = "$BaseUrl/api/v1$Path"
            $req = New-Object System.Net.Http.HttpRequestMessage ([System.Net.Http.HttpMethod]::Get), $url
            if ($Token) {
                $req.Headers.Authorization = New-Object System.Net.Http.Headers.AuthenticationHeaderValue('Bearer', $Token)
            }
            $resp = $client.SendAsync($req, [System.Net.Http.HttpCompletionOption]::ResponseHeadersRead).GetAwaiter().GetResult()
            $stream = $resp.Content.ReadAsStreamAsync().GetAwaiter().GetResult()
            $reader = New-Object System.IO.StreamReader($stream)
            $deadline = (Get-Date).AddMilliseconds($CollectMs)
            $cur = @{ id = $null; type = $null; data = $null }
            while ((Get-Date) -lt $deadline) {
                $line = $reader.ReadLine()
                if ($null -eq $line) { break }
                if ($line -eq '') {
                    if ($cur.type) {
                        [void]$events.Add([pscustomobject]@{ id = $cur.id; type = $cur.type; data = $cur.data })
                    }
                    $cur = @{ id = $null; type = $null; data = $null }
                    continue
                }
                if ($line.StartsWith('id:')) { $cur.id = $line.Substring(3).Trim() }
                elseif ($line.StartsWith('event:')) { $cur.type = $line.Substring(6).Trim() }
                elseif ($line.StartsWith('data:')) { $cur.data = $line.Substring(5).Trim() }
            }
        }
        catch { }
        finally { $client.Dispose() }
        return $events
    } -ArgumentList $baseUrl, $Path, $Token, $CollectMs
}

function Get-SseEvents {
    param([string]$Path, [string]$Token, [int]$CollectMs = 5000)
    $job = Start-SseCollector -Path $Path -Token $Token -CollectMs $CollectMs
    $waitSec = [int][math]::Ceiling($CollectMs / 1000) + 20
    $null = Wait-Job $job -Timeout $waitSec
    $events = @(Receive-Job $job)
    Stop-Job $job -ErrorAction SilentlyContinue
    Remove-Job $job -Force -ErrorAction SilentlyContinue
    return $events
}

function Start-Api {
    $out = Join-Path $env:TEMP ("ishtar-gate-out-{0}.log" -f ([guid]::NewGuid().ToString('N')))
    $err = Join-Path $env:TEMP ("ishtar-gate-err-{0}.log" -f ([guid]::NewGuid().ToString('N')))
    $proc = Start-Process -FilePath $serverExe -WorkingDirectory $repoRoot -PassThru `
        -RedirectStandardOutput $out -RedirectStandardError $err
    return [pscustomobject]@{ Proc = $proc; Out = $out; Err = $err }
}

function Wait-Health {
    param([int]$TimeoutSec)
    $script:LastHealthError = ''
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    while ((Get-Date) -lt $deadline) {
        try {
            $r = Invoke-Api -Path '/health' -TimeoutSec 3
            if ($r.Status -eq 200 -and $r.Json.status -eq 'ok') { return $true }
            $script:LastHealthError = "status=$($r.Status) body=$($r.Body)"
        }
        catch { $script:LastHealthError = $_.Exception.Message }
        Start-Sleep -Milliseconds 500
    }
    return $false
}

function Stop-Api {
    param($Handle)
    if ($Handle -and $Handle.Proc -and -not $Handle.Proc.HasExited) {
        Stop-Process -Id $Handle.Proc.Id -Force -ErrorAction SilentlyContinue
        try { $Handle.Proc.WaitForExit(5000) | Out-Null } catch { }
    }
    $deadline = (Get-Date).AddSeconds(15)
    while ((Get-Date) -lt $deadline) {
        if (-not (Test-Port -Port $ApiPort)) { break }
        Start-Sleep -Milliseconds 300
    }
}

# --- Preconditions ------------------------------------------------------------

if (-not (Test-Path $envFile)) {
    throw ".env not found. Run ./scripts/init-dev.ps1 first."
}

$token = $null
foreach ($line in Get-Content -LiteralPath $envFile) {
    $trimmed = $line.Trim()
    if ($trimmed.Length -eq 0 -or $trimmed.StartsWith('#')) { continue }
    $split = $trimmed.Split('=', 2)
    if ($split.Count -ne 2) { continue }
    $key = $split[0].Trim()
    $value = $split[1].Trim()
    Set-Item -Path "Env:$key" -Value $value
    if ($key -eq 'ISHTAR_AUTH_TOKEN') { $token = $value }
}

if ([string]::IsNullOrWhiteSpace($token)) {
    throw "ISHTAR_AUTH_TOKEN is empty in .env. Run ./scripts/init-dev.ps1."
}

if (Test-Port -Port $ApiPort) {
    throw "Port $ApiPort is already in use. Stop dev.ps1 (or any running API) before running the gate."
}

Write-Host 'Building ishtar-server...' -ForegroundColor Cyan
cargo build -p ishtar-server
if ($LASTEXITCODE -ne 0) { throw "cargo build -p ishtar-server failed with exit code $LASTEXITCODE" }
if (-not (Test-Path $serverExe)) { throw "server binary not found at $serverExe" }

# --- Run ----------------------------------------------------------------------

$handle = $null
try {
    Write-Host "Starting API on $baseUrl ..." -ForegroundColor Cyan
    $handle = Start-Api
    if (-not (Wait-Health -TimeoutSec $HealthTimeoutSec)) {
        $log = ''
        if (Test-Path $handle.Err) { $log = Get-Content $handle.Err -Raw }
        $outLog = ''
        if (Test-Path $handle.Out) { $outLog = Get-Content $handle.Out -Raw }
        throw "API did not become healthy within $HealthTimeoutSec s. lastError=[$($script:LastHealthError)] stderr=[$log] stdout=[$outLog]"
    }
    Assert-True $true 'API builds and starts'

    # 1. Health + readiness.
    $health = Invoke-Api -Path '/health'
    Assert-True ($health.Status -eq 200 -and $health.Json.status -eq 'ok') 'Health returns ok' "status=$($health.Status) body=$($health.Body)"
    $ready = Invoke-Api -Path '/ready'
    Assert-True ($ready.Status -eq 200 -and $ready.Json.status -eq 'ok') 'Readiness returns ok' "status=$($ready.Status) body=$($ready.Body)"

    # 2. Auth enforcement.
    $noToken = Invoke-Api -Path '/projects'
    Assert-True ($noToken.Status -eq 401) 'Missing token is rejected (401)' "status=$($noToken.Status)"
    $wrongToken = Invoke-Api -Path '/projects' -Token 'definitely-not-the-token'
    Assert-True ($wrongToken.Status -eq 401) 'Wrong token is rejected (401)' "status=$($wrongToken.Status)"

    # 3. Live SSE delivery of a newly created project.
    $liveJob = Start-SseCollector -Path '/events?after=0' -Token $token -CollectMs 8000
    Start-Sleep -Seconds 2  # let the subscriber connect and finish history replay

    $projectName = "Gate Project $(Get-Date -Format 'yyyyMMddHHmmss')"
    $createBody = (@{ name = $projectName } | ConvertTo-Json -Compress)
    $created = Invoke-Api -Method 'POST' -Path '/projects' -Token $token -Body $createBody
    Assert-True ($created.Status -eq 201) 'Create project returns 201' "status=$($created.Status) body=$($created.Body)"
    $projectId = $created.Json.id
    Assert-True ([string]::IsNullOrWhiteSpace($projectId) -eq $false) 'Create project returns an id' "id=$projectId"

    $null = Wait-Job $liveJob -Timeout 30
    $liveEvents = @(Receive-Job $liveJob)
    Stop-Job $liveJob -ErrorAction SilentlyContinue
    Remove-Job $liveJob -Force -ErrorAction SilentlyContinue

    $liveMatch = $liveEvents | Where-Object {
        $_.type -eq 'project.created' -and $_.data -and ($_.data | ConvertFrom-Json).data.id -eq $projectId
    }
    Assert-True ($null -ne $liveMatch) 'Live SSE delivers project.created' "events=$($liveEvents.Count)"

    # 4. The project is listed.
    $list = Invoke-Api -Path '/projects' -Token $token
    $listed = $list.Json.items | Where-Object { $_.id -eq $projectId }
    Assert-True ($null -ne $listed) 'Created project is listed' "status=$($list.Status)"

    # 5. Replay from the durable log.
    $replay = Get-SseEvents -Path '/events?after=0' -Token $token -CollectMs 5000
    $replayMatch = $replay | Where-Object {
        $_.type -eq 'project.created' -and $_.data -and ($_.data | ConvertFrom-Json).data.id -eq $projectId
    }
    Assert-True ($null -ne $replayMatch) 'Event log replays project.created' "events=$($replay.Count)"

    # 6. Restart the API and confirm durability.
    Write-Host 'Restarting API ...' -ForegroundColor Cyan
    Stop-Api -Handle $handle
    $handle = Start-Api
    if (-not (Wait-Health -TimeoutSec $HealthTimeoutSec)) {
        throw 'API did not become healthy after restart'
    }
    Assert-True $true 'API restarts cleanly'

    $afterList = Invoke-Api -Path '/projects' -Token $token
    $afterListed = $afterList.Json.items | Where-Object { $_.id -eq $projectId }
    Assert-True ($null -ne $afterListed) 'Project survives API restart' "status=$($afterList.Status)"

    $afterReplay = Get-SseEvents -Path '/events?after=0' -Token $token -CollectMs 5000
    $afterMatch = $afterReplay | Where-Object {
        $_.type -eq 'project.created' -and $_.data -and ($_.data | ConvertFrom-Json).data.id -eq $projectId
    }
    Assert-True ($null -ne $afterMatch) 'Event survives API restart' "events=$($afterReplay.Count)"

    Write-Host ''
    Write-Host "Gate project: $projectName ($projectId)"
}
finally {
    Stop-Api -Handle $handle
}

Write-Host ''
if ($script:Failures -eq 0) {
    Write-Host "PHASE 0 GATE PASSED ($script:Checks checks)" -ForegroundColor Green
    exit 0
}
else {
    Write-Host "PHASE 0 GATE FAILED ($script:Failures of $script:Checks checks failed)" -ForegroundColor Red
    exit 1
}