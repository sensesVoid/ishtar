<#
.SYNOPSIS
    AUT-06 recovery drill: misfire handling after worker downtime,
    hard-kill mid-task recovery, retry re-arm, and duplicate checks.

.DESCRIPTION
    Scratch-only drill. It creates its own disposable PostgreSQL
    container (loopback port only, database `ishtar_aut06_drill`),
    its own scratch data/Mem_Gods directories under %TEMP%, and its
    own worker processes. It never touches the shared `ishtar`
    database, the shared Mem_Gods root, or any production service,
    and it needs no real secrets (the auth token below is a dummy
    value scoped to the scratch database it creates).

    Steps:
      1. Seed an every-minute schedule and stop the worker.
      2. Wait out the downtime, restart the worker, and assert the
         configured misfire policy (tasks for run/catch-up
         occurrences, `skipped` rows preserving every missed
         `scheduled_for`, `next_run_at` advanced past now).
      3. Seed a RUNNING task + execution, hard-kill the worker,
         restart, and assert the task fails `worker_restarted`,
         its execution is `INTERRUPTED`, terminal tasks are
         untouched, and the linked job run re-arms then retries
         (attempt 2) per its retry policy.
      4. Assert no duplicate tasks/runs were created anywhere.

    The script exits non-zero on the first failed assertion and
    always cleans up the container, worker processes, and scratch
    directories it created (pass -KeepOnFailure to keep them for
    debugging; the paths are printed).

.EXAMPLE
    ./scripts/recovery-drill.ps1
    ./scripts/recovery-drill.ps1 -MisfirePolicy skip
    ./scripts/recovery-drill.ps1 -WorkerDowntimeMinutes 1   # faster local run
#>
[CmdletBinding()]
param(
    # Loopback port for the scratch PostgreSQL container.
    [int]$PgPort = 15446,
    # Simulated worker downtime in minutes (brief default: 3).
    [int]$WorkerDowntimeMinutes = 3,
    # Misfire policy seeded on the drill schedule.
    [ValidateSet('skip', 'run_once', 'catch_up')]
    [string]$MisfirePolicy = 'run_once',
    # Keep container/dirs/logs after a failure for debugging.
    [switch]$KeepOnFailure
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot
if ($WorkerDowntimeMinutes -lt 1) {
    throw 'WorkerDowntimeMinutes must be >= 1'
}

# --- scratch identity (everything below is owned by this script) ---
$runSuffix = [Guid]::NewGuid().ToString('N').Substring(0, 8)
$containerName = "ishtar_aut06_drill_pg_$runSuffix"
$scratchDir = Join-Path $env:TEMP "ishtar_aut06_drill_$runSuffix"
$databaseUrl = "postgres://ishtar:ishtar@127.0.0.1:$PgPort/ishtar_aut06_drill"
$workerExe = Join-Path $repoRoot 'target/debug/ishtar-worker.exe'
$ownedWorkerPids = @()
$drillFailed = $false

function Invoke-Psql {
    param([Parameter(Mandatory)][string]$Sql)
    $out = docker exec $containerName psql -q -U ishtar -d ishtar_aut06_drill -t -A -c $Sql 2>&1
    if ($LASTEXITCODE -ne 0) { throw "psql failed ($Sql): $out" }
    return ($out | Out-String).Trim()
}

function Assert-Equal {
    param([string]$What, [string]$Expected, [string]$Actual)
    if ($Expected -ne $Actual) {
        throw "ASSERT FAILED: $What -- expected '$Expected', got '$Actual'"
    }
    Write-Host "  ok: $What = $Actual"
}

function Wait-Until {
    param([Parameter(Mandatory)][string]$What, [int]$TimeoutSec = 120, [Parameter(Mandatory)][scriptblock]$Condition)
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    while ((Get-Date) -lt $deadline) {
        try { if (& $Condition) { Write-Host "  ok: $What"; return } } catch { }
        Start-Sleep -Seconds 2
    }
    throw "timed out after ${TimeoutSec}s waiting for: $What"
}

function Start-DrillWorker {
    param([Parameter(Mandatory)][string]$LogTag)
    $stdout = Join-Path $scratchDir "worker-$LogTag.out.log"
    $stderr = Join-Path $scratchDir "worker-$LogTag.err.log"
    $proc = Start-Process -FilePath $workerExe -WorkingDirectory $scratchDir `
        -RedirectStandardOutput $stdout -RedirectStandardError $stderr -PassThru
    $script:ownedWorkerPids += $proc.Id
    Write-Host "worker started (pid $($proc.Id), logs $stdout)"
    return $proc
}

function Stop-DrillWorker {
    param([Parameter(Mandatory)][int]$PidToStop, [switch]$Graceful)
    $proc = Get-Process -Id $PidToStop -ErrorAction SilentlyContinue
    if (-not $proc) { return }
    if ($proc.ProcessName -ne 'ishtar-worker') {
        throw "refusing to stop pid $PidToStop (process is '$($proc.ProcessName)', not ishtar-worker)"
    }
    if ($Graceful) {
        # No SIGINT channel from PowerShell for a console child; the
        # drill worker treats process termination as the hard stop.
        Stop-Process -Id $PidToStop -ErrorAction SilentlyContinue
    } else {
        Stop-Process -Id $PidToStop -Force -ErrorAction SilentlyContinue
    }
    Wait-Until "worker pid $PidToStop exited" -TimeoutSec 30 -Condition {
        -not (Get-Process -Id $PidToStop -ErrorAction SilentlyContinue)
    }
}

try {
    # --- preflight: never disturb anything we did not create ---
    if (docker ps -a --filter "name=$containerName" --format '{{.Names}}') {
        throw "container $containerName already exists; refusing to reuse it"
    }
    $portProbe = New-Object System.Net.Sockets.TcpClient
    try {
        $iar = $portProbe.BeginConnect('127.0.0.1', $PgPort, $null, $null)
        if ($iar.AsyncWaitHandle.WaitOne(300)) {
            throw "port $PgPort is already in use; pick another with -PgPort"
        }
    } catch [System.Net.Sockets.SocketException] { }
    finally { $portProbe.Close() }
    if (-not (Get-Command docker -ErrorAction SilentlyContinue)) {
        throw 'docker is required for the scratch PostgreSQL container'
    }

    New-Item -ItemType Directory -Force -Path `
        (Join-Path $scratchDir 'data'), (Join-Path $scratchDir 'mem_gods') | Out-Null

    # --- scratch PostgreSQL (loopback only) ---
    docker run -d --name $containerName `
        -e POSTGRES_USER=ishtar -e POSTGRES_PASSWORD=ishtar `
        -e POSTGRES_DB=ishtar_aut06_drill `
        -p "127.0.0.1:$PgPort`:5432" postgres:16 | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'failed to start scratch PostgreSQL container' }
    Wait-Until 'scratch PostgreSQL ready' -TimeoutSec 90 -Condition {
        (docker exec $containerName pg_isready -U ishtar -d ishtar_aut06_drill 2>&1) -match 'accepting connections'
    }

    # --- build + start the drill worker against scratch only ---
    Push-Location $repoRoot
    try {
        cargo build -p ishtar-worker
        if ($LASTEXITCODE -ne 0) { throw 'cargo build -p ishtar-worker failed' }
    } finally { Pop-Location }
    if (-not (Test-Path $workerExe)) { throw "worker binary not found at $workerExe" }

    $env:DATABASE_URL = $databaseUrl
    $env:ISHTAR_AUTH_TOKEN = 'aut06-drill-scratch-token'
    $env:ISHTAR_DATA_DIR = Join-Path $scratchDir 'data'
    $env:MEM_GODS_DB_ROOT = Join-Path $scratchDir 'mem_gods'
    $env:OPENCODE_BASE_URL = 'http://127.0.0.1:9'
    $env:ISHTAR_RUN_MIGRATIONS = 'true'
    Remove-Item Env:OPENCODE_AUTH_TOKEN -ErrorAction SilentlyContinue

    $worker = Start-DrillWorker 'boot'
    Wait-Until 'worker heartbeat written' -TimeoutSec 120 -Condition {
        (Invoke-Psql 'SELECT count(*) FROM worker_heartbeats') -ge 1
    }

    # Stop before seeding so the first due occurrence cannot fire
    # before the downtime window starts.
    Stop-DrillWorker -PidToStop $worker.Id

    # --- seed: agent + every-minute schedule (first due next minute) ---
    # Ids are generated client-side (no RETURNING capture parsing).
    $agentId = [Guid]::NewGuid().ToString()
    $jobId = [Guid]::NewGuid().ToString()
    Invoke-Psql "INSERT INTO agents (id, name, instructions) VALUES ('$agentId', 'Drill', 'x')" | Out-Null
    Invoke-Psql @"
INSERT INTO scheduled_jobs (id, project_id, name, cron, timezone, agent_id, objective, enabled, next_run_at, misfire_policy, retry_policy)
VALUES ('$jobId', NULL, 'DrillTick', '* * * * *', 'UTC', '$agentId', 'drill work', true,
        date_trunc('minute', now()) + interval '1 minute', '$MisfirePolicy',
        jsonb_build_object('max_attempts', 3, 'backoff_secs', 60))
"@ | Out-Null
    $seedNext = Invoke-Psql "SELECT next_run_at FROM scheduled_jobs WHERE id = '$jobId'"
    Write-Host "seeded schedule $jobId (policy $MisfirePolicy, first due $seedNext, agent $agentId)"

    # --- wait out downtime, restart, assert misfire ---
    $downUntil = (Get-Date).AddMinutes($WorkerDowntimeMinutes).AddSeconds(75)
    Write-Host "worker stopped; waiting out ${WorkerDowntimeMinutes}m downtime (+75s grace so the oldest miss is misfired)..."
    while ((Get-Date) -lt $downUntil) { Start-Sleep -Seconds 5 }

    $worker = Start-DrillWorker 'misfire'
    Wait-Until 'misfire backlog claimed (job_runs rows exist)' -TimeoutSec 120 -Condition {
        [int](Invoke-Psql "SELECT count(*) FROM job_runs WHERE job_id = '$jobId'") -ge 1
    }
    # Let the first scheduler cycles settle, then assert from the DB.
    Start-Sleep -Seconds 12

    $tail = Invoke-Psql @"
SELECT 'runs=' || count(*)
     || ' skipped=' || count(*) FILTER (WHERE status = 'skipped')
     || ' created_tasks=' || count(*) FILTER (WHERE task_id IS NOT NULL)
     || ' next_run_at=' || coalesce((SELECT next_run_at::text FROM scheduled_jobs WHERE id = '$jobId'), 'NULL')
     || ' enabled=' || (SELECT enabled::text FROM scheduled_jobs WHERE id = '$jobId')
FROM job_runs WHERE job_id = '$jobId'
"@
    Write-Host "misfire outcome: $tail"
    $runsCount = [int](Invoke-Psql "SELECT count(*) FROM job_runs WHERE job_id = '$jobId'")
    $skippedCount = [int](Invoke-Psql "SELECT count(*) FROM job_runs WHERE job_id = '$jobId' AND status = 'skipped'")
    $taskCount = [int](Invoke-Psql "SELECT count(*) FROM tasks WHERE idempotency_key LIKE 'schedule:${jobId}:%'")
    $expectedTasks = switch ($MisfirePolicy) {
        'skip' { 0 }
        'run_once' { 1 }
        'catch_up' { [Math]::Min(10, $runsCount) }
    }
    if ($runsCount -lt 2) { throw "expected a multi-occurrence backlog, got $runsCount job_runs" }
    Assert-Equal 'misfire-policy task count' "$expectedTasks" "$taskCount"
    Assert-Equal 'skipped preserves every other missed occurrence' "$($runsCount - $expectedTasks)" "$skippedCount"
    $nextAfter = Invoke-Psql "SELECT (next_run_at > now() - interval '30 seconds')::text FROM scheduled_jobs WHERE id = '$jobId'"
    Assert-Equal 'next_run_at advanced past claim time' 'true' "$nextAfter".ToLowerInvariant()
    # most-recent run occurrence for run_once / oldest-first for catch_up
    if ($MisfirePolicy -eq 'run_once') {
        $ranOcc = Invoke-Psql "SELECT max(scheduled_for)::text FROM job_runs WHERE job_id = '$jobId' AND task_id IS NOT NULL"
        $maxOcc = Invoke-Psql "SELECT max(scheduled_for)::text FROM job_runs WHERE job_id = '$jobId'"
        Assert-Equal 'run_once ran the most recent missed occurrence' $maxOcc $ranOcc
    }

    # --- hard-kill mid-task: seeded RUNNING task must fail cleanly ---
    $victimId = [Guid]::NewGuid().ToString()
    $victimExec = [Guid]::NewGuid().ToString()
    $doneId = [Guid]::NewGuid().ToString()
    $linkedRun = [Guid]::NewGuid().ToString()
    Invoke-Psql "INSERT INTO tasks (id, agent_id, objective, status) VALUES ('$victimId', '$agentId', 'mid-task victim', 'RUNNING')" | Out-Null
    Invoke-Psql "INSERT INTO executions (id, task_id, attempt, status) VALUES ('$victimExec', '$victimId', 1, 'RUNNING')" | Out-Null
    Invoke-Psql "INSERT INTO tasks (id, agent_id, objective, status) VALUES ('$doneId', '$agentId', 'already done', 'COMPLETED')" | Out-Null
    Invoke-Psql "INSERT INTO job_runs (id, job_id, task_id, scheduled_for, status, attempt) VALUES ('$linkedRun', '$jobId', '$victimId', now() - interval '10 minutes', 'running', 1)" | Out-Null

    Stop-DrillWorker -PidToStop $worker.Id
    # Startup recovery only fires when no peer heartbeat is live
    # (30s freshness); wait out that window before restarting.
    Start-Sleep -Seconds 35
    $worker = Start-DrillWorker 'recover'
    Wait-Until 'victim task failed worker_restarted' -TimeoutSec 120 -Condition {
        (Invoke-Psql "SELECT status || ':' || coalesce(error->>'code', '') FROM tasks WHERE id = '$victimId'") -eq 'FAILED:worker_restarted'
    }
    Assert-Equal 'victim execution interrupted' 'INTERRUPTED' `
        (Invoke-Psql "SELECT status FROM executions WHERE id = '$victimExec'")
    Assert-Equal 'completed task untouched by recovery' 'COMPLETED' `
        (Invoke-Psql "SELECT status FROM tasks WHERE id = '$doneId'")

    # Retry re-arm: terminal sync sets next_attempt_at (transient +
    # attempts remain); fast-forward the scratch clock, then the
    # retry claim must create attempt 2 and ready the same task.
    Wait-Until 'linked job run re-armed' -TimeoutSec 60 -Condition {
        (Invoke-Psql "SELECT (next_attempt_at IS NOT NULL)::text FROM job_runs WHERE id = '$linkedRun'") -eq 'true'
    }
    Invoke-Psql "UPDATE job_runs SET next_attempt_at = now() WHERE id = '$linkedRun'" | Out-Null
    Wait-Until 'retry attempt 2 claimed' -TimeoutSec 90 -Condition {
        (Invoke-Psql "SELECT count(*) FROM job_runs WHERE job_id = '$jobId' AND scheduled_for = (SELECT scheduled_for FROM job_runs WHERE id = '$linkedRun') AND attempt = 2") -ge 1
    }
    # The retry claim returns the task to READY; the worker loop may
    # already have claimed it again (READY -> RUNNING) by the time we
    # look — either proves the retry fired. FAILED would not.
    $retryClaimed = Invoke-Psql "SELECT (status IN ('READY', 'RUNNING'))::text FROM tasks WHERE id = '$victimId'"
    Assert-Equal 'task claimed for retry attempt (READY or RUNNING)' 'true' "$retryClaimed".ToLowerInvariant()

    # --- global duplicate checks ---
    $dupTasks = Invoke-Psql "SELECT count(*) FROM (SELECT idempotency_key FROM tasks WHERE idempotency_key IS NOT NULL GROUP BY idempotency_key HAVING count(*) > 1) d"
    Assert-Equal 'duplicate idempotency keys' '0' $dupTasks
    $dupRuns = Invoke-Psql "SELECT count(*) FROM (SELECT job_id, scheduled_for, attempt FROM job_runs GROUP BY 1, 2, 3 HAVING count(*) > 1) d"
    Assert-Equal 'duplicate (job, scheduled_for, attempt) runs' '0' $dupRuns

    Write-Host ''
    Write-Host 'RECOVERY DRILL PASSED'
    Write-Host "  policy=$MisfirePolicy missed_runs=$runsCount tasks=$taskCount skipped=$skippedCount"
}
catch {
    $drillFailed = $true
    Write-Host "RECOVERY DRILL FAILED: $($_.Exception.Message)"
    if ($KeepOnFailure) {
        Write-Host "keeping scratch dir $scratchDir and container $containerName debugging artifacts"
    }
}
finally {
    foreach ($pidToStop in $ownedWorkerPids) {
        try { Stop-DrillWorker -PidToStop $pidToStop } catch { Write-Warning "cleanup stop failed for pid ${pidToStop}: $($_.Exception.Message)" }
    }
    docker rm -f $containerName 2>$null | Out-Null
    if (-not $drillFailed -or -not $KeepOnFailure) {
        if (Test-Path $scratchDir) { Remove-Item $scratchDir -Recurse -Force -ErrorAction SilentlyContinue }
    }
}

if ($drillFailed) { exit 1 }
exit 0
