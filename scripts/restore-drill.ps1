<#
.SYNOPSIS
    EXT-07 restore drill: full backup -> wipe -> restore -> smoke on
    scratch infrastructure only.

.DESCRIPTION
    Scratch-only integration test for scripts/backup.ps1,
    scripts/restore.ps1, and scripts/smoke-restore.ps1. It creates its
    own disposable PostgreSQL container (loopback port only, database
    `ishtar_ext07_verify`), its own scratch data/Mem_Gods directories
    under %TEMP%\opencode\ishtar_ext07_verify, and its own API/worker
    processes. It never touches the shared `ishtar` database, the
    shared Mem_Gods root, or any production service; the auth token
    below is a dummy value scoped to the scratch database it creates.

    Steps:
      1. Start scratch API; seed a project, an artifact upload, a
         memory fact, an agent + enabled schedule (forced due), and a
         task waiting on a pending approval.
      2. Stop the API. Run backup.ps1 (-RequireStopped, retention on)
         and assert the manifest (version/schema/checksums), retention
         pruning, and a sentinel scan (the scratch auth token and
         `_execution_token` markers appear nowhere in the backup or
         the API logs).
      3. Tamper a copy of the backup; restore must fail BEFORE any
         wipe (sentinel file + DB row untouched).
      4. Wipe the scratch database and source dirs. Run restore.ps1
         (-Wipe -RunMigrations -Smoke) into fresh target dirs.
      5. Assert: project/artifact rows back, schema tail is the
         recorded version, the pending approval expired and its task
         failed `approval_expired`, and a standalone smoke-restore.ps1
         run passes (health/ready/audit/projects/events/memory/
         schedule run/artifact download).
      6. Start the scratch worker; assert the restored schedule fires
         (job_runs row with a task).

    Exits non-zero on the first failed assertion. Cleanup always
    removes the owned container/processes/scratch dirs unless
    -KeepOnFailure is passed.
#>
[CmdletBinding()]
param(
    [int]$PgPort = 15474,
    [int]$ApiPort = 3117,
    [string]$ContainerName = 'ishtar_ext07_verify',
    [string]$DatabaseName = 'ishtar_ext07_verify',
    [switch]$KeepOnFailure
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot
$backupPs1 = Join-Path $PSScriptRoot 'backup.ps1'
$restorePs1 = Join-Path $PSScriptRoot 'restore.ps1'
$smokePs1 = Join-Path $PSScriptRoot 'smoke-restore.ps1'
$serverExe = Join-Path $repoRoot 'target/debug/ishtar-server.exe'
$workerExe = Join-Path $repoRoot 'target/debug/ishtar-worker.exe'
$sidecarPy = Join-Path $repoRoot 'integrations/mem-gods/sidecar.py'
$databaseUrl = "postgres://ishtar:ishtar@127.0.0.1:$PgPort/$DatabaseName"
$baseUrl = "http://127.0.0.1:$ApiPort"
$Token = 'ext07-drill-scratch-token'

$runTag = [Guid]::NewGuid().ToString('N').Substring(0, 8)
$scratchRoot = Join-Path $env:TEMP "opencode\ishtar_ext07_verify\run-$runTag"
$srcData = Join-Path $scratchRoot 'src-data'
$srcMem = Join-Path $scratchRoot 'src-mem'
$rstData = Join-Path $scratchRoot 'rst-data'
$rstMem = Join-Path $scratchRoot 'rst-mem'
$dailyDir = Join-Path $scratchRoot 'backups\daily'
$backupDir = Join-Path $dailyDir 'b1'
$tamperedDir = Join-Path $scratchRoot 'backups\tampered'
$ownedPids = @()
$drillFailed = $false
$expectedSchema = 21

try { Add-Type -AssemblyName System.Net.Http -ErrorAction Stop } catch { }

function Assert-True {
    param([bool]$Condition, [string]$Name, [string]$Detail = '')
    if (-not $Condition) {
        $suffix = if ($Detail) { "  ($Detail)" } else { '' }
        throw "ASSERT FAILED: $Name$suffix"
    }
    Write-Host "  ok: $Name"
}

function Assert-Equal {
    param([string]$What, [string]$Expected, [string]$Actual)
    Assert-True ($Expected -eq $Actual) "$What = $Actual" "expected '$Expected'"
}

function Invoke-Psql {
    param([Parameter(Mandatory)][string]$Sql, [string]$TargetDb = $DatabaseName)
    $out = docker exec $ContainerName psql -q -U ishtar -d $TargetDb -t -A -v ON_ERROR_STOP=1 -c $Sql 2>&1
    if ($LASTEXITCODE -ne 0) { throw "psql failed ($Sql): $out" }
    return (($out | Out-String).Trim())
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

function Test-PortFree {
    param([int]$Port)
    $client = New-Object System.Net.Sockets.TcpClient
    try {
        $iar = $client.BeginConnect('127.0.0.1', $Port, $null, $null)
        $ok = $iar.AsyncWaitHandle.WaitOne(300)
        if ($ok) { $client.EndConnect($iar); return $false }
        return $true
    } catch [System.Net.Sockets.SocketException] { return $true }
    finally { $client.Close() }
}

function Invoke-Api {
    param(
        [string]$Method = 'GET',
        [string]$Path,
        [string]$Body,
        [string]$IdempotencyKey,
        [int]$TimeoutSec = 60,
        [bool]$UseToken = $true,
        [string]$Base = $baseUrl,
        [string]$Tok = $Token
    )
    $client = New-Object System.Net.Http.HttpClient
    $client.Timeout = [TimeSpan]::FromSeconds($TimeoutSec)
    try {
        $req = New-Object System.Net.Http.HttpRequestMessage ([System.Net.Http.HttpMethod]::new($Method)), "$Base$Path"
        if ($UseToken) {
            $req.Headers.Authorization = New-Object System.Net.Http.Headers.AuthenticationHeaderValue('Bearer', $Tok)
        }
        if ($IdempotencyKey) { $null = $req.Headers.Add('Idempotency-Key', $IdempotencyKey) }
        if ($Body) {
            $req.Content = New-Object System.Net.Http.StringContent($Body, [System.Text.Encoding]::UTF8, 'application/json')
        }
        $resp = $client.SendAsync($req).GetAwaiter().GetResult()
        $text = $resp.Content.ReadAsStringAsync().GetAwaiter().GetResult()
        $json = $null
        if ($text) { try { $json = $text | ConvertFrom-Json } catch { $json = $null } }
        return [pscustomobject]@{ Status = [int]$resp.StatusCode; Body = $text; Json = $json }
    } finally { $client.Dispose() }
}

function Set-ScratchEnv {
    param([Parameter(Mandatory)][string]$DataDir, [Parameter(Mandatory)][string]$MemRoot)
    $env:DATABASE_URL = $databaseUrl
    $env:ISHTAR_AUTH_TOKEN = $Token
    $env:ISHTAR_ENV = 'dev'
    $env:ISHTAR_BIND_ADDR = "127.0.0.1:$ApiPort"
    $env:ISHTAR_RUN_MIGRATIONS = 'true'
    $env:ISHTAR_DATA_DIR = $DataDir
    $env:OPENCODE_BASE_URL = 'http://127.0.0.1:9'
    $env:MEM_GODS_DB_ROOT = $MemRoot
    $env:MEM_GODS_PYTHON = 'python'
    $env:MEM_GODS_SIDECAR = $sidecarPy
    $env:MEM_GODS_TIMEOUT_MS = '15000'
    $env:MEM_GODS_RECALL_TIMEOUT_MS = '5000'
    Remove-Item Env:OPENCODE_AUTH_TOKEN -ErrorAction SilentlyContinue
}

function Start-Owned {
    param([Parameter(Mandatory)][string]$Exe, [Parameter(Mandatory)][string]$Tag, [Parameter(Mandatory)][string]$ExpectedName)
    $stdout = Join-Path $scratchRoot "$Tag.out.log"
    $stderr = Join-Path $scratchRoot "$Tag.err.log"
    $proc = Start-Process -FilePath $Exe -WorkingDirectory $repoRoot `
        -RedirectStandardOutput $stdout -RedirectStandardError $stderr -PassThru
    $script:ownedPids += $proc.Id
    $actual = (Get-Process -Id $proc.Id).ProcessName
    if ($actual -ne $ExpectedName) { throw "started pid $($proc.Id) is '$actual', expected '$ExpectedName'" }
    Write-Host "$ExpectedName started (pid $($proc.Id), logs $stdout)"
    return [pscustomobject]@{ Proc = $proc; Out = $stdout; Err = $stderr }
}

function Stop-Owned {
    param([Parameter(Mandatory)][int]$PidToStop, [Parameter(Mandatory)][string]$ExpectedName)
    $proc = Get-Process -Id $PidToStop -ErrorAction SilentlyContinue
    if (-not $proc) { return }
    if ($proc.ProcessName -ne $ExpectedName) {
        throw "refusing to stop pid $PidToStop (process is '$($proc.ProcessName)', not '$ExpectedName')"
    }
    $null = taskkill /PID $PidToStop /T /F 2>$null
    Wait-Until "pid $PidToStop ($ExpectedName) exited" -TimeoutSec 30 -Condition {
        -not (Get-Process -Id $PidToStop -ErrorAction SilentlyContinue)
    }
}

function Test-BytesContain {
    param([Parameter(Mandatory)][string]$Path, [Parameter(Mandatory)][string]$Needle)
    $bytes = [System.IO.File]::ReadAllBytes($Path)
    $latin1 = [System.Text.Encoding]::GetEncoding(28591)
    return ($latin1.GetString($bytes).IndexOf($Needle) -ge 0)
}

try {
    # --- preflight -----------------------------------------------------
    if (-not (Get-Command docker -ErrorAction SilentlyContinue)) { throw 'docker is required' }
    if (-not (Get-Command curl.exe -ErrorAction SilentlyContinue)) { throw 'curl.exe is required for the SSE replay check' }
    if (docker ps -a --filter "name=$ContainerName" --format '{{.Names}}') {
        throw "container $ContainerName already exists; refusing to reuse it"
    }
    if (-not (Test-PortFree $PgPort)) { throw "port $PgPort already in use; pick another with -PgPort" }
    if (-not (Test-PortFree $ApiPort)) { throw "port $ApiPort already in use; pick another with -ApiPort" }
    if ($DatabaseName -notmatch '^[A-Za-z0-9_]+$') { throw "unsafe database name '$DatabaseName'" }

    New-Item -ItemType Directory -Force -Path $srcData, $srcMem, $dailyDir | Out-Null

    # Retention fixtures: 8 stale "daily" backups (dummy manifests with
    # staggered mtimes); the real backup lands as the 9th and pruning
    # to 7 must remove the two oldest.
    1..8 | ForEach-Object {
        $old = Join-Path $dailyDir ("old{0}" -f $_)
        New-Item -ItemType Directory -Force -Path $old | Out-Null
        Set-Content -Path (Join-Path $old 'manifest.json') -Value '{}' -Encoding ASCII
        (Get-Item $old).LastWriteTime = (Get-Date).AddDays(-$_)
        (Get-Item (Join-Path $old 'manifest.json')).LastWriteTime = (Get-Date).AddDays(-$_)
    }

    # --- scratch PostgreSQL --------------------------------------------
    docker run -d --name $ContainerName `
        -e POSTGRES_USER=ishtar -e POSTGRES_PASSWORD=ishtar `
        -e POSTGRES_DB=$DatabaseName `
        -p "127.0.0.1:$PgPort`:5432" postgres:16 | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'failed to start scratch PostgreSQL container' }
    Wait-Until 'scratch PostgreSQL ready' -TimeoutSec 90 -Condition {
        (docker exec $ContainerName pg_isready -U ishtar -d $DatabaseName 2>&1) -match 'accepting connections'
    }

    Push-Location $repoRoot
    try {
        cargo build -p ishtar-server -p ishtar-worker
        if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
    } finally { Pop-Location }
    if (-not (Test-Path $serverExe)) { throw "server binary not found at $serverExe" }
    if (-not (Test-Path $workerExe)) { throw "worker binary not found at $workerExe" }

    # --- start source API and seed --------------------------------------
    Set-ScratchEnv -DataDir $srcData -MemRoot $srcMem
    $api = Start-Owned -Exe $serverExe -Tag 'api-src' -ExpectedName 'ishtar-server'
    Wait-Until 'scratch API healthy' -TimeoutSec 180 -Condition {
        try { (Invoke-Api -Path '/api/v1/health' -UseToken $false -TimeoutSec 3).Status -eq 200 } catch { $false }
    }
    Assert-Equal '_sqlx_migrations tail after boot' "$expectedSchema" `
        (Invoke-Psql 'SELECT max(version) FROM _sqlx_migrations')

    $project = Invoke-Api -Method 'POST' -Path '/api/v1/projects' `
        -Body (@{ name = "EXT07 Drill $runTag" } | ConvertTo-Json -Compress)
    Assert-True ($project.Status -eq 201) 'seed: create project 201' "status=$($project.Status) body=$($project.Body)"
    $projectId = $project.Json.id
    if (-not $projectId) { throw 'project creation returned no id' }
    Write-Host "  seeded project $projectId"

    # Artifact upload (multipart, same shape as the API tests use).
    $client = New-Object System.Net.Http.HttpClient
    try {
        $form = New-Object System.Net.Http.MultipartFormDataContent
        $bytes = [System.Text.Encoding]::UTF8.GetBytes("ext07-artifact-bytes-$runTag")
        $fileContent = New-Object System.Net.Http.ByteArrayContent @(,$bytes)
        $fileContent.Headers.ContentType = New-Object System.Net.Http.Headers.MediaTypeHeaderValue('text/plain')
        $form.Add($fileContent, 'file', 'notes.txt')
        $form.Add((New-Object System.Net.Http.StringContent($projectId)), 'project_id')
        $req = New-Object System.Net.Http.HttpRequestMessage ([System.Net.Http.HttpMethod]::new('POST')), "$baseUrl/api/v1/artifacts"
        $req.Headers.Authorization = New-Object System.Net.Http.Headers.AuthenticationHeaderValue('Bearer', $Token)
        $req.Content = $form
        $resp = $client.SendAsync($req).GetAwaiter().GetResult()
        $respText = $resp.Content.ReadAsStringAsync().GetAwaiter().GetResult()
        Assert-True ([int]$resp.StatusCode -eq 201) 'seed: artifact upload 201' "status=$([int]$resp.StatusCode) body=$respText"
        $artifactId = ($respText | ConvertFrom-Json).id
    } finally { $client.Dispose() }
    if (-not $artifactId) { throw 'artifact upload returned no id' }
    Write-Host "  seeded artifact $artifactId"

    $scope = "project:$projectId"
    $remember = Invoke-Api -Method 'POST' -Path '/api/v1/memories/remember' `
        -IdempotencyKey "ext07-drill-remember-$runTag" `
        -Body (@{ scope = $scope; statement = "The ext07 drill hamster cage is violet $runTag"; reason = 'ext07 drill seed'; actor = 'user' } | ConvertTo-Json -Compress)
    Assert-True ($remember.Status -eq 201) 'seed: memory remember 201' "status=$($remember.Status) body=$($remember.Body)"
    $factId = [int64]$remember.Json.item.id
    if (-not $factId) { throw 'remember returned no fact id' }
    Write-Host "  seeded memory fact $factId (scope $scope)"

    $agentId = [Guid]::NewGuid().ToString()
    Invoke-Psql "INSERT INTO agents (id, name, instructions) VALUES ('$agentId', 'EXT07 Drill Agent', 'drill')" | Out-Null
    $schedule = Invoke-Api -Method 'POST' -Path '/api/v1/schedules' -Body (@{
        name = 'EXT07 Drill Tick'
        agent_id = $agentId
        objective = 'ext07 drill scheduled work'
        cron = '0 9 * * *'
        timezone = 'UTC'
        misfire_policy = 'run_once'
        retry_policy = @{ max_attempts = 2; backoff_secs = 30 }
        enabled = $true
    } | ConvertTo-Json -Compress)
    Assert-True ($schedule.Status -eq 201) 'seed: schedule create 201' "status=$($schedule.Status) body=$($schedule.Body)"
    $scheduleId = $schedule.Json.id
    # Force due-in-the-past so the restored schedule fires on worker start.
    Invoke-Psql "UPDATE scheduled_jobs SET next_run_at = now() - interval '1 minute' WHERE id = '$scheduleId'" | Out-Null
    $seededNextRunAt = Invoke-Psql "SELECT next_run_at::text FROM scheduled_jobs WHERE id = '$scheduleId'"
    Write-Host "  seeded schedule $scheduleId (agent $agentId, forced due at $seededNextRunAt)"

    # Pending approval on a WAITING_APPROVAL task (restart must expire it).
    $approvalTaskId = [Guid]::NewGuid().ToString()
    $approvalId = [Guid]::NewGuid().ToString()
    $payloadHash = 'b' * 64
    Invoke-Psql "INSERT INTO tasks (id, agent_id, objective, status) VALUES ('$approvalTaskId', '$agentId', 'ext07 pending approval victim', 'WAITING_APPROVAL')" | Out-Null
    Invoke-Psql "INSERT INTO approvals (id, task_id, action, payload_hash, payload, risk, status, expires_at, agent_id, tool_key) VALUES ('$approvalId', '$approvalTaskId', 'filesystem.write', '$payloadHash', jsonb_build_object('args', jsonb_build_object('path', 'ext07.txt')), 'low', 'pending', now() + interval '1 hour', '$agentId', 'filesystem.write')" | Out-Null
    Write-Host "  seeded pending approval $approvalId on task $approvalTaskId"

    # --- stop API, backup ------------------------------------------------
    Stop-Owned -PidToStop $api.Proc.Id -ExpectedName 'ishtar-server'

    try {
        & $backupPs1 -BackupDir $backupDir -DatabaseUrl $databaseUrl `
            -DataDir $srcData -MemGodsRoot $srcMem -RequireStopped `
            -Container $ContainerName -ApiPort $ApiPort -RetentionDaily 7 -RetentionWeekly 4 -ApplyRetention
    } catch { throw "backup.ps1 failed: $($_.Exception.Message)" }
    Write-Host "  ok: backup.ps1 completed"

    $manifestPath = Join-Path $backupDir 'manifest.json'
    Assert-True (Test-Path $manifestPath) 'manifest.json written'
    $manifestText = Get-Content $manifestPath -Raw
    $manifest = $manifestText | ConvertFrom-Json
    Assert-Equal 'manifest version' '1' "$($manifest.version)"
    Assert-Equal 'manifest schema_version' "$expectedSchema" "$($manifest.schema_version)"
    Assert-True (-not [string]::IsNullOrWhiteSpace([string]$manifest.app_version)) 'manifest app_version present' "$($manifest.app_version)"
    Assert-True (-not [string]::IsNullOrWhiteSpace([string]$manifest.created_at)) 'manifest created_at present'
    $dumpEntry = @($manifest.checksums | Where-Object { $_.path -eq 'database.dump' })
    Assert-True ($dumpEntry.Count -eq 1) 'manifest checksums include database.dump'
    Assert-True (@($manifest.checksums).Count -gt 2) 'manifest checksums cover data/mem trees' "count=$(@($manifest.checksums).Count)"
    Assert-True ($manifestText.IndexOf($Token) -lt 0) 'manifest contains no auth token sentinel'
    Assert-True ($manifestText.IndexOf('_execution_token') -lt 0) 'manifest contains no _execution_token sentinel'
    Assert-True ($manifestText.IndexOf('postgres://') -lt 0) 'manifest contains no DATABASE_URL sentinel'

    # Retention: daily/ held 8 stale + b1 = 9 -> keep newest 7.
    $dailyLeft = @(Get-ChildItem $dailyDir -Directory | Select-Object -ExpandProperty Name)
    Assert-True ($dailyLeft.Count -eq 7) 'retention kept 7 daily backups' "left=$($dailyLeft -join ',')"
    Assert-True ($dailyLeft -contains 'b1') 'retention kept the fresh backup'
    Assert-True (-not ($dailyLeft -contains 'old8')) 'retention pruned the oldest daily backup'
    Assert-True (-not ($dailyLeft -contains 'old7')) 'retention pruned the second-oldest daily backup'

    # Sentinel scan: scratch token in no backup file and no API log.
    $backupFiles = Get-ChildItem $backupDir -Recurse -File
    foreach ($f in $backupFiles) {
        Assert-True (-not (Test-BytesContain -Path $f.FullName -Needle $Token)) `
            "sentinel token absent from backup file $($f.FullName.Substring($backupDir.Length))"
    }
    foreach ($log in @($api.Out, $api.Err)) {
        if (Test-Path $log) {
            Assert-True (-not (Test-BytesContain -Path $log -Needle $Token)) `
                "sentinel token absent from API log $(Split-Path -Leaf $log)"
        }
    }

    # --- checksum mismatch must fail before any wipe ---------------------
    Copy-Item $backupDir $tamperedDir -Recurse
    $victim = Get-ChildItem (Join-Path $tamperedDir 'data-dir') -Recurse -File | Select-Object -First 1
    if (-not $victim) { throw 'no data-dir file available to tamper in drill' }
    $tamperBytes = [System.IO.File]::ReadAllBytes($victim.FullName)
    if ($tamperBytes.Length -eq 0) { $tamperBytes = [byte[]]@(65) }
    $tamperBytes[0] = $tamperBytes[0] -bxor 0xFF
    [System.IO.File]::WriteAllBytes($victim.FullName, $tamperBytes)

    $KEEP = Join-Path $scratchRoot 'tgt-data\KEEP.txt'
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $KEEP) | Out-Null
    Set-Content -Path $KEEP -Value 'do-not-delete' -Encoding ASCII
    $projectsBefore = Invoke-Psql "SELECT count(*) FROM projects WHERE id = '$projectId'"

    $tamperFailed = $false; $tamperOut = ''
    try {
        & $restorePs1 -BackupDir $tamperedDir -DatabaseUrl $databaseUrl `
            -DataDir (Join-Path $scratchRoot 'tgt-data') -MemGodsRoot (Join-Path $scratchRoot 'tgt-mem') `
            -ScratchRoot (Join-Path $env:TEMP 'opencode') -RequireStopped `
            -Container $ContainerName -ApiPort $ApiPort -AuthToken $Token -SkipSmoke
    } catch { $tamperFailed = $true; $tamperOut = $_.Exception.Message }
    Assert-True $tamperFailed 'tampered restore fails' "out=$tamperOut"
    Assert-True (Test-Path $KEEP) 'tampered restore left target sentinel untouched'
    Assert-Equal 'tampered restore left DB untouched (project still there)' $projectsBefore `
        (Invoke-Psql "SELECT count(*) FROM projects WHERE id = '$projectId'")

    # --- I-1: preflight failures must happen BEFORE any wipe --------------
    # Each case targets fresh sentinel dirs; a correct restore.ps1 throws
    # during preflight (container/tools/server), leaving sentinels + DB
    # row untouched. A restore that checks tools only after wiping fails
    # the KEEP assertions (this is the RED for the preflight fix).
    $hasLocalPgTools = (Get-Command psql -ErrorAction SilentlyContinue) -and (Get-Command pg_restore -ErrorAction SilentlyContinue)

    # Case A: invalid container (explicit -Container must be validated).
    $pfAData = Join-Path $scratchRoot 'pf-a-data'
    $pfAMem = Join-Path $scratchRoot 'pf-a-mem'
    New-Item -ItemType Directory -Force -Path $pfAData, $pfAMem | Out-Null
    Set-Content -Path (Join-Path $pfAData 'KEEP.txt') -Value 'pf-a' -Encoding ASCII
    Set-Content -Path (Join-Path $pfAMem 'KEEP.txt') -Value 'pf-a' -Encoding ASCII
    $pfAFailed = $false
    try {
        & $restorePs1 -BackupDir $backupDir -DatabaseUrl $databaseUrl `
            -DataDir $pfAData -MemGodsRoot $pfAMem `
            -ScratchRoot (Join-Path $env:TEMP 'opencode') -Wipe -RequireStopped -RunMigrations `
            -Container 'ishtar_ext07_no_such_container' -ApiPort $ApiPort -AuthToken $Token -SkipSmoke
    } catch { $pfAFailed = $true }
    Assert-True $pfAFailed 'I-1A invalid container: restore fails'
    Assert-True (Test-Path (Join-Path $pfAData 'KEEP.txt')) 'I-1A invalid container: data target untouched (no wipe)'
    Assert-True (Test-Path (Join-Path $pfAMem 'KEEP.txt')) 'I-1A invalid container: mem target untouched (no wipe)'
    Assert-Equal 'I-1A invalid container: DB untouched' $projectsBefore `
        (Invoke-Psql "SELECT count(*) FROM projects WHERE id = '$projectId'")

    # Case B: no PG tools (no -Container and none on PATH on this host).
    if (-not $hasLocalPgTools) {
        $pfBData = Join-Path $scratchRoot 'pf-b-data'
        $pfBMem = Join-Path $scratchRoot 'pf-b-mem'
        New-Item -ItemType Directory -Force -Path $pfBData, $pfBMem | Out-Null
        Set-Content -Path (Join-Path $pfBData 'KEEP.txt') -Value 'pf-b' -Encoding ASCII
        Set-Content -Path (Join-Path $pfBMem 'KEEP.txt') -Value 'pf-b' -Encoding ASCII
        $pfBFailed = $false
        try {
            & $restorePs1 -BackupDir $backupDir -DatabaseUrl $databaseUrl `
                -DataDir $pfBData -MemGodsRoot $pfBMem `
                -ScratchRoot (Join-Path $env:TEMP 'opencode') -Wipe -RequireStopped -RunMigrations `
                -ApiPort $ApiPort -AuthToken $Token -SkipSmoke
        } catch { $pfBFailed = $true }
        Assert-True $pfBFailed 'I-1B no PG tools: restore fails'
        Assert-True (Test-Path (Join-Path $pfBData 'KEEP.txt')) 'I-1B no PG tools: data target untouched (no wipe)'
        Assert-True (Test-Path (Join-Path $pfBMem 'KEEP.txt')) 'I-1B no PG tools: mem target untouched (no wipe)'
        Assert-Equal 'I-1B no PG tools: DB untouched' $projectsBefore `
            (Invoke-Psql "SELECT count(*) FROM projects WHERE id = '$projectId'")
    } else {
        Write-Host '  skip: I-1B no-tools case (local psql/pg_restore present on this host)'
    }

    # Case C: missing server binary (API needed for migrations/smoke).
    $pfCData = Join-Path $scratchRoot 'pf-c-data'
    $pfCMem = Join-Path $scratchRoot 'pf-c-mem'
    New-Item -ItemType Directory -Force -Path $pfCData, $pfCMem | Out-Null
    Set-Content -Path (Join-Path $pfCData 'KEEP.txt') -Value 'pf-c' -Encoding ASCII
    Set-Content -Path (Join-Path $pfCMem 'KEEP.txt') -Value 'pf-c' -Encoding ASCII
    $pfCFailed = $false
    try {
        & $restorePs1 -BackupDir $backupDir -DatabaseUrl $databaseUrl `
            -DataDir $pfCData -MemGodsRoot $pfCMem `
            -ScratchRoot (Join-Path $env:TEMP 'opencode') -Wipe -RequireStopped -RunMigrations `
            -Container $ContainerName -ServerExe (Join-Path $scratchRoot 'no-such-server.exe') `
            -ApiPort $ApiPort -AuthToken $Token -SkipSmoke
    } catch { $pfCFailed = $true }
    Assert-True $pfCFailed 'I-1C missing server binary: restore fails'
    Assert-True (Test-Path (Join-Path $pfCData 'KEEP.txt')) 'I-1C missing server binary: data target untouched (no wipe)'
    Assert-True (Test-Path (Join-Path $pfCMem 'KEEP.txt')) 'I-1C missing server binary: mem target untouched (no wipe)'
    Assert-Equal 'I-1C missing server binary: DB untouched' $projectsBefore `
        (Invoke-Psql "SELECT count(*) FROM projects WHERE id = '$projectId'")

    # --- wipe source, restore into fresh targets -------------------------
    Invoke-Psql "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = '$DatabaseName' AND pid <> pg_backend_pid()" | Out-Null
    Invoke-Psql "DROP DATABASE $DatabaseName" -TargetDb 'postgres'
    Invoke-Psql "CREATE DATABASE $DatabaseName" -TargetDb 'postgres'
    Assert-Equal 'database wiped (no app tables)' '0' (Invoke-Psql "SELECT count(*) FROM pg_tables WHERE schemaname = 'public'")
    Remove-Item $srcData -Recurse -Force
    Remove-Item $srcMem -Recurse -Force

    try {
        & $restorePs1 -BackupDir $backupDir -DatabaseUrl $databaseUrl `
            -DataDir $rstData -MemGodsRoot $rstMem `
            -ScratchRoot (Join-Path $env:TEMP 'opencode') -Wipe -RequireStopped -RunMigrations `
            -Container $ContainerName -ApiPort $ApiPort -AuthToken $Token `
            -ExpectedProjectId $projectId -ExpectedArtifactId $artifactId `
            -ExpectedArtifactText "ext07-artifact-bytes-$runTag" `
            -ExpectedScheduleId $scheduleId -MemoryScope $scope -MemoryQuery 'ext07 drill hamster cage' -ExpectedMemoryId $factId
    } catch { throw "restore.ps1 failed: $($_.Exception.Message)" }
    Write-Host "  ok: restore.ps1 completed (incl. internal smoke)"
    Assert-Equal '_sqlx_migrations tail after restore' "$expectedSchema" `
        (Invoke-Psql 'SELECT max(version) FROM _sqlx_migrations')
    Assert-Equal 'project restored' '1' (Invoke-Psql "SELECT count(*) FROM projects WHERE id = '$projectId'")
    Assert-Equal 'artifact row restored' '1' (Invoke-Psql "SELECT count(*) FROM artifacts WHERE id = '$artifactId'")
    Assert-Equal 'schedule restored' '1' (Invoke-Psql "SELECT count(*) FROM scheduled_jobs WHERE id = '$scheduleId' AND enabled")
    Assert-Equal 'pending approval expired on API start' 'expired' `
        (Invoke-Psql "SELECT status FROM approvals WHERE id = '$approvalId'")
    Assert-Equal 'waiting task failed approval_expired' 'FAILED:approval_expired' `
        (Invoke-Psql "SELECT status || ':' || coalesce(error->>'code', '') FROM tasks WHERE id = '$approvalTaskId'")

    # --- standalone smoke against a fresh API on restored targets --------
    Set-ScratchEnv -DataDir $rstData -MemRoot $rstMem
    $env:ISHTAR_RUN_MIGRATIONS = 'false'
    $api2 = Start-Owned -Exe $serverExe -Tag 'api-rst' -ExpectedName 'ishtar-server'
    Wait-Until 'restored API healthy' -TimeoutSec 180 -Condition {
        try { (Invoke-Api -Path '/api/v1/health' -UseToken $false -TimeoutSec 3).Status -eq 200 } catch { $false }
    }
    try {
        & $smokePs1 -BaseUrl $baseUrl -Token $Token `
            -ExpectedProjectId $projectId -ExpectedArtifactId $artifactId `
            -ExpectedArtifactText "ext07-artifact-bytes-$runTag" `
            -ExpectedScheduleId $scheduleId -MemoryScope $scope -MemoryQuery 'ext07 drill hamster cage' -ExpectedMemoryId $factId -RunSchedule
    } catch { throw "smoke-restore.ps1 failed: $($_.Exception.Message)" }
    Write-Host "  ok: standalone smoke-restore.ps1 passed"
    Stop-Owned -PidToStop $api2.Proc.Id -ExpectedName 'ishtar-server'

    # --- I-2: restored schedule fires under the worker (non-vacuous) -----
    # The smokes above already created MANUAL runs (run-now: scheduled_for
    # = invocation time, task key contains ':manual:', next_run_at
    # untouched), so a bare "job_runs >= 1" assert would pass without any
    # scheduler firing. Require instead: a NEW run whose scheduled_for is
    # exactly the seeded due occurrence, a non-manual task behind it,
    # total count increased, and next_run_at advanced — all only possible
    # via the worker's scheduler claim.
    $runsBefore = [int](Invoke-Psql "SELECT count(*) FROM job_runs WHERE job_id = '$scheduleId'")
    $manualBefore = [int](Invoke-Psql "SELECT count(*) FROM job_runs r JOIN tasks t ON t.id = r.task_id WHERE r.job_id = '$scheduleId' AND t.idempotency_key LIKE '%:manual:%'")
    $schedRunsBefore = [int](Invoke-Psql "SELECT count(*) FROM job_runs WHERE job_id = '$scheduleId' AND scheduled_for = '$seededNextRunAt'::timestamptz")
    Assert-True ($manualBefore -ge 1) 'I-2 manual smoke runs exist pre-worker (vacuity trap armed)' "manual=$manualBefore total=$runsBefore"
    Assert-Equal 'I-2 no scheduled-occurrence run before worker' '0' "$schedRunsBefore"

    Set-ScratchEnv -DataDir $rstData -MemRoot $rstMem
    $worker = Start-Owned -Exe $workerExe -Tag 'worker-rst' -ExpectedName 'ishtar-worker'
    Wait-Until 'scheduled occurrence fired (run at seeded next_run_at)' -TimeoutSec 120 -Condition {
        [int](Invoke-Psql "SELECT count(*) FROM job_runs WHERE job_id = '$scheduleId' AND scheduled_for = '$seededNextRunAt'::timestamptz AND task_id IS NOT NULL") -ge 1
    }
    Stop-Owned -PidToStop $worker.Proc.Id -ExpectedName 'ishtar-worker'

    $runsAfter = [int](Invoke-Psql "SELECT count(*) FROM job_runs WHERE job_id = '$scheduleId'")
    Assert-True ($runsAfter -gt $runsBefore) 'I-2 job_runs count increased across worker start' "before=$runsBefore after=$runsAfter"
    $schedTaskOK = Invoke-Psql "SELECT count(*) FROM job_runs r JOIN tasks t ON t.id = r.task_id WHERE r.job_id = '$scheduleId' AND r.scheduled_for = '$seededNextRunAt'::timestamptz AND t.idempotency_key NOT LIKE '%:manual:%'"
    Assert-True ([int]$schedTaskOK -ge 1) 'I-2 scheduled (non-manual) task exists for seeded occurrence'
    $nextAdvanced = Invoke-Psql "SELECT (next_run_at > '$seededNextRunAt'::timestamptz)::text FROM scheduled_jobs WHERE id = '$scheduleId'"
    Assert-Equal 'I-2 next_run_at advanced by scheduler claim' 'true' "$nextAdvanced".ToLowerInvariant()

    Write-Host ''
    Write-Host 'RESTORE DRILL PASSED'
    Write-Host "  project=$projectId artifact=$artifactId memory=$factId schedule=$scheduleId schema=$expectedSchema"
}
catch {
    $drillFailed = $true
    Write-Host "RESTORE DRILL FAILED: $($_.Exception.Message)"
    if ($KeepOnFailure) {
        Write-Host "keeping scratch dir $scratchRoot and container $ContainerName for debugging"
    }
}
finally {
    foreach ($pidToStop in $ownedPids) {
        try {
            $p = Get-Process -Id $pidToStop -ErrorAction SilentlyContinue
            if ($p) {
                $expected = if ($p.ProcessName -eq 'ishtar-worker') { 'ishtar-worker' } else { 'ishtar-server' }
                Stop-Owned -PidToStop $pidToStop -ExpectedName $expected
            }
        } catch { Write-Warning "cleanup stop failed for pid ${pidToStop}: $($_.Exception.Message)" }
    }
    docker rm -f $ContainerName 2>$null | Out-Null
    if (-not $drillFailed -or -not $KeepOnFailure) {
        $resolvedTemp = [System.IO.Path]::GetFullPath((Join-Path $env:TEMP 'opencode\ishtar_ext07_verify'))
        $resolvedScratch = [System.IO.Path]::GetFullPath($scratchRoot)
        if ($resolvedScratch.StartsWith($resolvedTemp, [System.StringComparison]::OrdinalIgnoreCase) -and (Test-Path $resolvedScratch)) {
            Remove-Item -LiteralPath $resolvedScratch -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}

if ($drillFailed) { exit 1 }
exit 0
