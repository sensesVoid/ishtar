<#
.SYNOPSIS
    MEM-06 memory smoke: create a fact, recall it, correct it, recall
    again, archive it, recall again — against the real API + Mem_Gods
    sidecar, asserting the old fact is gone from current recall after
    correction and archive.

.DESCRIPTION
    Builds and starts a private ishtar-server on a scratch Postgres
    database (created for this run and dropped afterwards via the
    Docker Postgres container) and a scratch MEM_GODS_DB_ROOT under
    %TEMP% (deleted afterwards). The shared `ishtar` database is never
    touched: the only database this script creates/drops matches
    `ishtar_smoke_*`, inside the container named by -PostgresContainer.
    No credentials are embedded beyond the compose defaults already
    used by scripts/dev.ps1; the API token is generated per run and
    passed only through the child process environment.

    Recall surface: ISHTAR has no public recall endpoint (recall feeds
    chat prompts internally), so the smoke asserts the *current* fact
    set through `POST /api/v1/memories/search` (sidecar fact_current)
    plus `GET /api/v1/memories/{id}` provenance fields.

.EXAMPLE
    ./scripts/memory-smoke.ps1
    ./scripts/memory-smoke.ps1 -KeepDatabase   # keep the scratch DB for debugging
#>

[CmdletBinding()]
param(
    [int]$ApiPort = 3107,
    [string]$PostgresContainer = 'infrastructure-postgres-1',
    [string]$DatabaseName = '',
    [int]$HealthTimeoutSec = 120,
    [switch]$KeepDatabase
)

$ErrorActionPreference = 'Stop'

try { Add-Type -AssemblyName System.Net.Http -ErrorAction Stop } catch { }

$repoRoot = Split-Path -Parent $PSScriptRoot
$serverExe = Join-Path $repoRoot 'target/debug/ishtar-server.exe'
$baseUrl = "http://127.0.0.1:$ApiPort"
$runTag = [guid]::NewGuid().ToString('N').Substring(0, 8)
if (-not $DatabaseName) { $DatabaseName = "ishtar_smoke_$runTag" }
if ($DatabaseName -notmatch '^ishtar_smoke_[a-z0-9_]+$') {
    throw "DatabaseName '$DatabaseName' refused: this script only creates/drops ishtar_smoke_* databases."
}
$Token = "smoke-$runTag-$([guid]::NewGuid().ToString('N').Substring(0, 8))"
$scratchRoot = Join-Path $env:TEMP "ishtar-memory-smoke-$runTag"

$script:Failures = 0
$script:Checks = 0
$script:DbCreated = $false
$script:ServerHandle = $null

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
    catch { return $false }
    finally { $client.Close() }
}

function Invoke-Api {
    param(
        [string]$Method = 'GET',
        [string]$Path,
        [string]$Body,
        [string]$IdempotencyKey,
        [int]$TimeoutSec = 30,
        [bool]$UseToken = $true
    )
    $client = New-Object System.Net.Http.HttpClient
    $client.Timeout = [TimeSpan]::FromSeconds($TimeoutSec)
    try {
        $req = New-Object System.Net.Http.HttpRequestMessage ([System.Net.Http.HttpMethod]::new($Method)), "$baseUrl$Path"
        if ($UseToken) {
            $req.Headers.Authorization = New-Object System.Net.Http.Headers.AuthenticationHeaderValue('Bearer', $Token)
        }
        if ($IdempotencyKey) {
            $null = $req.Headers.Add('Idempotency-Key', $IdempotencyKey)
        }
        if ($Body) {
            $req.Content = New-Object System.Net.Http.StringContent($Body, [System.Text.Encoding]::UTF8, 'application/json')
        }
        $resp = $client.SendAsync($req).GetAwaiter().GetResult()
        $text = $resp.Content.ReadAsStringAsync().GetAwaiter().GetResult()
        $json = $null
        if ($text) { try { $json = $text | ConvertFrom-Json } catch { $json = $null } }
        return [pscustomobject]@{ Status = [int]$resp.StatusCode; Body = $text; Json = $json }
    }
    finally { $client.Dispose() }
}

function Invoke-Psql {
    param([string]$Sql)
    # Quoting stays boring on purpose: $DatabaseName is regex-validated
    # above and container/user come from parameters with safe defaults.
    docker exec $PostgresContainer psql -U ishtar -d postgres -v ON_ERROR_STOP=1 -c $Sql
    if ($LASTEXITCODE -ne 0) { throw "psql failed ($LASTEXITCODE) for: $Sql" }
}

function Stop-ServerProc {
    param($Handle)
    if (-not $Handle -or -not $Handle.Proc -or $Handle.Proc.HasExited) { return }
    # /T kills the supervised Python sidecar child along with the server.
    $null = taskkill /PID $Handle.Proc.Id /T /F 2>$null
    try { $Handle.Proc.WaitForExit(5000) | Out-Null } catch { }
    if (-not $Handle.Proc.HasExited) {
        Stop-Process -Id $Handle.Proc.Id -Force -ErrorAction SilentlyContinue
    }
}

function New-IdemKey {
    param([string]$Step)
    return "mem06-smoke-$runTag-$Step-$([guid]::NewGuid().ToString('N').Substring(0, 8))"
}

function Get-CurrentIds {
    param([string]$Scope, [string]$Query)
    $body = @{ scope = $Scope; query = $Query; limit = 10 } | ConvertTo-Json -Compress
    $resp = Invoke-Api -Method 'POST' -Path '/api/v1/memories/search' -Body $body
    if ($resp.Status -ne 200) { throw "search failed ($($resp.Status)): $($resp.Body)" }
    return @($resp.Json.items | ForEach-Object { [int64]$_.id })
}

# --- Preconditions ------------------------------------------------------------

if (Test-Port -Port $ApiPort) { throw "Port $ApiPort is already in use. Stop the process holding it before running the smoke." }
if (-not (Get-Command docker -ErrorAction SilentlyContinue)) {
    throw "docker is required to create the scratch Postgres database (container '$PostgresContainer')."
}
docker inspect $PostgresContainer *> $null
if ($LASTEXITCODE -ne 0) { throw "Postgres container '$PostgresContainer' not found. Pass -PostgresContainer with the running Postgres 16 container name." }

Write-Host 'Building ishtar-server...' -ForegroundColor Cyan
cargo build -p ishtar-server
if ($LASTEXITCODE -ne 0) { throw "cargo build -p ishtar-server failed with exit code $LASTEXITCODE" }
if (-not (Test-Path $serverExe)) { throw "server binary not found at $serverExe" }

# --- Run ----------------------------------------------------------------------

$savedEnv = @{}
foreach ($name in 'DATABASE_URL','ISHTAR_AUTH_TOKEN','ISHTAR_ENV','ISHTAR_BIND_ADDR','ISHTAR_RUN_MIGRATIONS','ISHTAR_DATA_DIR','OPENCODE_BASE_URL','MEM_GODS_DB_ROOT','MEM_GODS_PYTHON','MEM_GODS_SIDECAR','MEM_GODS_TIMEOUT_MS','MEM_GODS_RECALL_TIMEOUT_MS') {
    $savedEnv[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
}

try {
    Invoke-Psql -Sql "CREATE DATABASE `"$DatabaseName`""
    $script:DbCreated = $true
    Write-Host "Created scratch database $DatabaseName" -ForegroundColor Cyan

    $null = New-Item -ItemType Directory -Force -Path (Join-Path $scratchRoot 'memory'), (Join-Path $scratchRoot 'data')

    $env:DATABASE_URL = "postgres://ishtar:ishtar@localhost:5432/$DatabaseName"
    $env:ISHTAR_AUTH_TOKEN = $Token
    $env:ISHTAR_ENV = 'dev'
    $env:ISHTAR_BIND_ADDR = "127.0.0.1:$ApiPort"
    $env:ISHTAR_RUN_MIGRATIONS = 'true'
    $env:ISHTAR_DATA_DIR = Join-Path $scratchRoot 'data'
    # Memory routes/chat do not need OpenCode; the gateway is constructed
    # without connecting, so an unused loopback URL is fine here.
    $env:OPENCODE_BASE_URL = 'http://127.0.0.1:4099'
    $env:MEM_GODS_DB_ROOT = Join-Path $scratchRoot 'memory'
    if (-not $env:MEM_GODS_PYTHON) { $env:MEM_GODS_PYTHON = 'python' }
    $env:MEM_GODS_SIDECAR = Join-Path $repoRoot 'integrations/mem-gods/sidecar.py'
    $env:MEM_GODS_TIMEOUT_MS = '15000'
    $env:MEM_GODS_RECALL_TIMEOUT_MS = '5000'

    $out = Join-Path $scratchRoot 'server-out.log'
    $err = Join-Path $scratchRoot 'server-err.log'
    $proc = Start-Process -FilePath $serverExe -WorkingDirectory $repoRoot `
        -RedirectStandardOutput $out -RedirectStandardError $err -PassThru
    $script:ServerHandle = [pscustomobject]@{ Proc = $proc; Out = $out; Err = $err }

    $deadline = (Get-Date).AddSeconds($HealthTimeoutSec)
    $healthy = $false
    while ((Get-Date) -lt $deadline -and -not $healthy) {
        try {
            $h = Invoke-Api -Path '/api/v1/health' -UseToken $false -TimeoutSec 3
            $healthy = ($h.Status -eq 200)
        }
        catch { }
        if (-not $healthy) { Start-Sleep -Milliseconds 500 }
    }
    if (-not $healthy) {
        $apiErr = if (Test-Path $err) { Get-Content $err -Raw } else { '' }
        throw "API did not become healthy within $HealthTimeoutSec s. stderr=[$apiErr]"
    }
    Assert-True $true 'API + Mem_Gods sidecar start on scratch DB/root'

    $ready = Invoke-Api -Path '/api/v1/ready' -UseToken $false
    Assert-True ($ready.Status -eq 200 -and $ready.Json.status -eq 'ok' -and $ready.Json.memory -eq 'healthy') `
        '/ready reports ok + memory healthy' "status=$($ready.Status) body=$($ready.Body)"

    # Project scope (facts live in the per-project Mem_Gods DB file).
    $projectBody = (@{ name = "Memory Smoke $runTag" } | ConvertTo-Json -Compress)
    $project = Invoke-Api -Method 'POST' -Path '/api/v1/projects' -Body $projectBody
    Assert-True ($project.Status -eq 201) 'Create project returns 201' "status=$($project.Status) body=$($project.Body)"
    $projectId = $project.Json.id
    if (-not $projectId) { throw 'project creation returned no id' }
    $scope = "project:$projectId"

    # 1. Create fact A (blue cage) and recall/search it back with provenance.
    $statementA = "The memory smoke hamster cage is blue run $runTag"
    $remember = Invoke-Api -Method 'POST' -Path '/api/v1/memories/remember' -IdempotencyKey (New-IdemKey 'remember') -Body (@{
        scope = $scope; statement = $statementA; reason = 'memory smoke create'; actor = 'user'
    } | ConvertTo-Json -Compress)
    Assert-True ($remember.Status -eq 201) 'remember returns 201' "status=$($remember.Status) body=$($remember.Body)"
    $factA = [int64]$remember.Json.item.id
    if (-not $factA) { throw 'remember returned no fact id' }

    $ids = Get-CurrentIds -Scope $scope -Query 'memory smoke hamster cage blue'
    Assert-True ($ids -contains $factA) 'created fact appears in current search' "ids=$($ids -join ',')"

    $detail = Invoke-Api -Path "/api/v1/memories/$factA`?scope=$scope"
    Assert-True ($detail.Status -eq 200 -and $detail.Json.statement -eq $statementA -and $null -ne $detail.Json.tx_from) `
        'fact detail shows statement + provenance (tx_from)' "body=$($detail.Body)"

    # 2. Correct A -> B (green cage): B current, A retired and gone.
    $statementB = "The memory smoke hamster cage is green run $runTag"
    $correct = Invoke-Api -Method 'POST' -Path '/api/v1/memories/correct' -IdempotencyKey (New-IdemKey 'correct') -Body (@{
        scope = $scope; old_id = $factA; statement = $statementB; reason = 'memory smoke correction'; actor = 'user'
    } | ConvertTo-Json -Compress)
    Assert-True ($correct.Status -eq 201) 'correct returns 201' "status=$($correct.Status) body=$($correct.Body)"
    $factB = [int64]$correct.Json.item.id
    if (-not $factB -or $factB -eq $factA) { throw 'correct returned no new fact id' }

    $ids = Get-CurrentIds -Scope $scope -Query 'memory smoke hamster cage'
    Assert-True (($ids -contains $factB) -and -not ($ids -contains $factA)) `
        'after correction: new fact current, old fact gone' "ids=$($ids -join ',')"

    $oldDetail = Invoke-Api -Path "/api/v1/memories/$factA`?scope=$scope"
    Assert-True ($null -ne $oldDetail.Json.tx_to) 'corrected fact retired reversibly (tx_to set, row kept)' "body=$($oldDetail.Body)"

    # 3. Archive B: gone from current recall.
    $archiveBody = @{ scope = $scope; actor = 'user' } | ConvertTo-Json -Compress
    $archive = Invoke-Api -Method 'POST' -Path "/api/v1/memories/$factB/archive?scope=$scope" -IdempotencyKey (New-IdemKey 'archive') -Body $archiveBody
    Assert-True ($archive.Status -eq 200) 'archive returns 200' "status=$($archive.Status) body=$($archive.Body)"

    $ids = Get-CurrentIds -Scope $scope -Query 'memory smoke hamster cage'
    Assert-True (-not ($ids -contains $factB) -and -not ($ids -contains $factA)) `
        'after archive: fact gone from current recall' "ids=$($ids -join ',')"

    # 4. Reverse the archive, then archive again for a clean end state.
    $reverse = Invoke-Api -Method 'POST' -Path "/api/v1/memories/$factB/reverse?scope=$scope" -IdempotencyKey (New-IdemKey 'reverse') -Body $archiveBody
    Assert-True ($reverse.Status -eq 200) 'reverse (archive) returns 200' "status=$($reverse.Status) body=$($reverse.Body)"
    $ids = Get-CurrentIds -Scope $scope -Query 'memory smoke hamster cage'
    Assert-True ($ids -contains $factB) 'reverse restores archived fact to current' "ids=$($ids -join ',')"

    $archive2 = Invoke-Api -Method 'POST' -Path "/api/v1/memories/$factB/archive?scope=$scope" -IdempotencyKey (New-IdemKey 'rearchive') -Body $archiveBody
    Assert-True ($archive2.Status -eq 200) 'final archive returns 200' "status=$($archive2.Status) body=$($archive2.Body)"
    $ids = Get-CurrentIds -Scope $scope -Query 'memory smoke hamster cage'
    Assert-True (-not ($ids -contains $factB) -and -not ($ids -contains $factA)) `
        'final state: neither fact current (old fact gone after correction/archive)' "ids=$($ids -join ',')"

    $ready = Invoke-Api -Path '/api/v1/ready' -UseToken $false
    Assert-True ($ready.Status -eq 200 -and $ready.Json.status -eq 'ok') '/ready still ok at end' "body=$($ready.Body)"
}
finally {
    Stop-ServerProc -Handle $script:ServerHandle

    if ($script:DbCreated -and -not $KeepDatabase) {
        try { Invoke-Psql -Sql "DROP DATABASE IF EXISTS `"$DatabaseName`" WITH (FORCE)"; Write-Host "Dropped scratch database $DatabaseName" -ForegroundColor Cyan }
        catch { Write-Host "WARNING: could not drop scratch database $DatabaseName : $($_.Exception.Message)" -ForegroundColor Yellow }
    }
    elseif ($script:DbCreated) {
        Write-Host "Kept scratch database $DatabaseName (-KeepDatabase)" -ForegroundColor Yellow
    }

    # Scratch cleanup is guarded: only ever remove our own temp prefix.
    $resolvedTemp = [System.IO.Path]::GetTempPath().TrimEnd('\')
    $resolvedScratch = [System.IO.Path]::GetFullPath($scratchRoot)
    if ($resolvedScratch.StartsWith("$resolvedTemp\ishtar-memory-smoke-", [System.StringComparison]::OrdinalIgnoreCase) -and (Test-Path $resolvedScratch)) {
        Remove-Item -LiteralPath $resolvedScratch -Recurse -Force -ErrorAction SilentlyContinue
    }

    foreach ($name in $savedEnv.Keys) {
        [Environment]::SetEnvironmentVariable($name, $savedEnv[$name], 'Process')
    }
}

Write-Host ''
if ($script:Failures -eq 0) {
    Write-Host "MEMORY SMOKE PASSED ($script:Checks checks)" -ForegroundColor Green
    exit 0
}
else {
    Write-Host "MEMORY SMOKE FAILED ($script:Failures of $script:Checks checks failed)" -ForegroundColor Red
    exit 1
}
