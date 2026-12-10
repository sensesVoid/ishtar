<#
.SYNOPSIS
    EXT-07 restore: verify a backup manifest (checksums, sentinels,
    symlink escapes) BEFORE touching anything, then restore Postgres,
    the data dir, and the Mem_Gods root from that one manifest.

.DESCRIPTION
    Fail-closed order:
      1. Verify manifest.json (version=1, timestamps, app/schema
         versions), scan it for secret sentinels (`_execution_token`,
         `postgres://`, `DATABASE_URL`, bearer/password/api-key
         markers), reject symlink escapes inside the backup, and
         recompute every SHA-256/size checksum. Any mismatch throws
         BEFORE any deletion or database change.
      2. Require the API+worker stopped (-RequireStopped; or the
         documented -AllowRunning -MaintenanceConfirm risk path).
      3. Preflight BEFORE any wipe: resolve and validate the
         PostgreSQL tool path (explicit -Container wins and is
         validated incl. in-container pg_restore/psql; otherwise
         local psql+pg_restore must exist), and when the API will
         start (-RunMigrations or smoke) validate the server binary,
         Mem_Gods sidecar, and smoke script. Any failure throws with
         targets and database untouched.
      4. Wipe/create target dirs (-Wipe required for non-empty
         targets), drop+recreate the target database, pg_restore the
         custom-format dump, copy data-dir/ and mem-gods-db-root/.
      5. Optionally start the API (-RunMigrations): migrations run to
         the current/latest schema and the recorded schema_version is
         verified afterwards (restoring an older backup with a newer
         binary migrates FORWARD past the recording and fails the
         equality check by design — restore with the matching app
         version). Starting the API also runs restart recovery:
         WAITING_APPROVAL tasks get their pending approvals expired
         (approval_expired), never left actionable.
      6. Smoke (-Smoke, default; -SkipSmoke to skip) runs
         scripts/smoke-restore.ps1 against the started API.

    Safety: -ScratchOnly is the default. Targets must sit under
    -ScratchRoot (default %TEMP%\opencode) and the database name must
    look scratch-scoped. The shared Mem_Gods root
    (C:\Users\geral\mem_gods), the repo tree, and repo `.dev` are
    refused as targets even with -AllowNonScratch. The script never
    kills processes it did not start and never prints the database
    URL or auth token.

    PostgreSQL tools: explicit -Container <postgres:16 container>
    (validated in preflight, run via docker exec/docker cp) wins;
    otherwise local psql+pg_restore are required.

    Exit behaviour: throws on failure (non-zero when run via -File);
    never calls `exit` so it is safe to invoke with `&` from a drill.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$BackupDir,
    [string]$DatabaseUrl = $env:DATABASE_URL,
    [string]$DataDir = '',
    [string]$MemGodsRoot = '',
    [string]$ScratchRoot = (Join-Path $env:TEMP 'opencode'),
    [bool]$ScratchOnly = $true,
    [switch]$AllowNonScratch,
    [switch]$Wipe,
    [switch]$RequireStopped,
    [switch]$AllowRunning,
    [switch]$MaintenanceConfirm,
    [switch]$RunMigrations,
    [switch]$Smoke,
    [switch]$SkipSmoke,
    [int]$RestoreSchemaVersion = 0,
    [string]$Container = '',
    [int]$ApiPort = 3117,
    [string]$AuthToken = $env:ISHTAR_AUTH_TOKEN,
    [string]$ServerExe = '',
    [string]$MemGodsSidecar = '',
    [string]$ExpectedProjectId = '',
    [string]$ExpectedArtifactId = '',
    [string]$ExpectedArtifactText = '',
    [string]$ExpectedScheduleId = '',
    [string]$MemoryScope = '',
    [string]$MemoryQuery = '',
    [string]$ExpectedMemoryId = ''
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot
$smokePs1 = Join-Path $PSScriptRoot 'smoke-restore.ps1'

function Get-CanonicalPath {
    param([Parameter(Mandatory)][string]$Path)
    if (Test-Path -LiteralPath $Path) { return (Resolve-Path -LiteralPath $Path).Path }
    return [System.IO.Path]::GetFullPath($Path)
}

function Test-PathInside {
    param([string]$Child, [string]$Parent)
    $c = $Child.TrimEnd('\')
    $p = $Parent.TrimEnd('\')
    return ($c.Equals($p, [System.StringComparison]::OrdinalIgnoreCase) -or
        $c.StartsWith("$p\", [System.StringComparison]::OrdinalIgnoreCase))
}

function Assert-Stopped {
    param([int]$Port)
    $running = @(Get-Process -Name 'ishtar-server', 'ishtar-worker' -ErrorAction SilentlyContinue)
    if ($running.Count -gt 0) {
        throw "ishtar processes are running ($((@($running | ForEach-Object { "$($_.ProcessName)#$($_.Id)" }) -join ', '))); stop API+worker first (restore never kills them for you)"
    }
    if ($Port -gt 0) {
        $client = New-Object System.Net.Sockets.TcpClient
        try {
            $iar = $client.BeginConnect('127.0.0.1', $Port, $null, $null)
            if ($iar.AsyncWaitHandle.WaitOne(400)) {
                $client.EndConnect($iar)
                throw "port $Port is accepting connections (API still up?); stop the API first"
            }
        } catch [System.Net.Sockets.SocketException] { }
        finally { $client.Close() }
    }
}

function ConvertFrom-DatabaseUrl {
    param([Parameter(Mandatory)][string]$Url)
    if ($Url -notmatch '^postgres(?:ql)?://([^:/@]+)(?::([^@]+))?@([^:/]+)(?::(\d+))?/([^?]+)') {
        throw 'DatabaseUrl is not a recognisable postgres URL (value not printed)'
    }
    return [pscustomobject]@{ User = $Matches[1]; Db = $Matches[5] }
}

function Invoke-AdminPsql {
    param([Parameter(Mandatory)][string]$Sql)
    if ($script:UseContainer) {
        $out = docker exec $script:Container psql -q -U $script:PgUser -d postgres -t -A -v ON_ERROR_STOP=1 -c $Sql 2>&1
        if ($LASTEXITCODE -ne 0) { throw "admin psql (container) failed: $out" }
    } else {
        $out = psql $script:MaintenanceUrl -t -A -v ON_ERROR_STOP=1 -c $Sql 2>&1
        if ($LASTEXITCODE -ne 0) { throw "admin psql failed: $out" }
    }
    return (($out | Out-String).Trim())
}

function Invoke-TargetPsqlScalar {
    param([Parameter(Mandatory)][string]$Sql)
    if ($script:UseContainer) {
        $out = docker exec $script:Container psql -q -U $script:PgUser -d $script:PgDb -t -A -c $Sql 2>&1
        if ($LASTEXITCODE -ne 0) { throw "target psql (container) failed: $out" }
    } else {
        $out = psql $script:EffectiveDatabaseUrl -t -A -c $Sql 2>&1
        if ($LASTEXITCODE -ne 0) { throw "target psql failed: $out" }
    }
    return (($out | Out-String).Trim())
}

function Copy-TreeContents {
    param(
        [Parameter(Mandatory)][string]$Source,
        [Parameter(Mandatory)][string]$Destination
    )
    New-Item -ItemType Directory -Force -Path $Destination | Out-Null
    $children = @(Get-ChildItem -LiteralPath $Source -Force -ErrorAction Stop)
    if ($children.Count -eq 0) { return 0 }
    Copy-Item -Path (Join-Path $Source '*') -Destination $Destination -Recurse -Force
    return @(Get-ChildItem -LiteralPath $Destination -Recurse -File -Force).Count
}

function Test-ProtectedTarget {
    param([string]$Canon)
    $protected = @(
        'C:\Users\geral\mem_gods',
        (Join-Path $env:USERPROFILE 'mem_gods'),
        $script:RepoCanon,
        (Join-Path $script:RepoCanon '.dev')
    )
    foreach ($p in $protected) {
        $pc = Get-CanonicalPath $p
        if ((Test-PathInside $Canon $pc) -or (Test-PathInside $pc $Canon)) { return $pc }
    }
    return $null
}

# --- parameter validation ---------------------------------------------------
if ([string]::IsNullOrWhiteSpace($DatabaseUrl)) { throw 'DatabaseUrl is required (pass -DatabaseUrl or set DATABASE_URL)' }
if ([string]::IsNullOrWhiteSpace($DataDir)) { throw 'DataDir target is required (pass -DataDir)' }
if ([string]::IsNullOrWhiteSpace($MemGodsRoot)) { throw 'MemGodsRoot target is required (pass -MemGodsRoot)' }
if ($RequireStopped -and $AllowRunning) { throw '-RequireStopped and -AllowRunning are mutually exclusive' }
if (-not $RequireStopped -and -not $AllowRunning) {
    throw 'pass -RequireStopped (verify API+worker stopped) or -AllowRunning -MaintenanceConfirm (documented risk path)'
}
if ($AllowRunning -and -not $MaintenanceConfirm) { throw '-AllowRunning requires -MaintenanceConfirm' }
if ($Smoke -and $SkipSmoke) { throw '-Smoke and -SkipSmoke are mutually exclusive' }
$doSmoke = -not $SkipSmoke

$script:RepoCanon = Get-CanonicalPath $repoRoot
$backupCanon = Get-CanonicalPath $BackupDir
if (-not (Test-Path $backupCanon -PathType Container)) { throw "BackupDir does not exist: $BackupDir" }
$dataCanon = Get-CanonicalPath $DataDir
$memCanon = Get-CanonicalPath $MemGodsRoot
$scratchCanon = Get-CanonicalPath $ScratchRoot
$tempOpencodeCanon = Get-CanonicalPath (Join-Path $env:TEMP 'opencode')

$pg = ConvertFrom-DatabaseUrl $DatabaseUrl
if ($pg.Db -notmatch '^[A-Za-z0-9_]+$') { throw 'database name in DatabaseUrl is not a plain identifier' }
$script:PgUser = $pg.User
$script:PgDb = $pg.Db
$script:EffectiveDatabaseUrl = $DatabaseUrl
$script:MaintenanceUrl = ($DatabaseUrl -replace '/[^/?]+(\?.*)?$', '/postgres$1')

if ($AllowNonScratch) { $ScratchOnly = $false }
if ($ScratchOnly) {
    if (-not (Test-PathInside $scratchCanon $tempOpencodeCanon)) {
        throw "ScratchRoot must live under %TEMP%\opencode (got $ScratchRoot)"
    }
    foreach ($pair in @(@($dataCanon, 'DataDir'), @($memCanon, 'MemGodsRoot'))) {
        $target = $pair[0]; $label = $pair[1]
        if (-not (Test-PathInside $target $scratchCanon) -or $target.Equals($scratchCanon, [System.StringComparison]::OrdinalIgnoreCase)) {
            throw "$label target must be strictly inside ScratchRoot in scratch mode: $($pair[0])"
        }
    }
    if ($pg.Db -eq 'ishtar' -or $pg.Db -eq 'postgres' -or $pg.Db -notmatch '(?i)scratch|verify|smoke|drill|ext07|restore') {
        throw "database '$($pg.Db)' does not look scratch-scoped; scratch restore refuses it (use -AllowNonScratch deliberately)"
    }
} else {
    Write-Warning 'NON-SCRATCH restore: targets are outside the scratch sandbox. Protected shared paths are still refused.'
}
if ($pg.Db -eq 'postgres') { throw 'refusing to drop/restore the postgres maintenance database' }
foreach ($pair in @(@($dataCanon, 'DataDir'), @($memCanon, 'MemGodsRoot'))) {
    $hit = Test-ProtectedTarget -Canon $pair[0]
    if ($hit) { throw "$($pair[1]) target overlaps protected path '$hit'; refusing" }
}
if ((Test-PathInside $dataCanon $memCanon) -or (Test-PathInside $memCanon $dataCanon)) {
    throw 'DataDir and MemGodsRoot targets must be separate, non-nested directories'
}
foreach ($pair in @(@($dataCanon, 'DataDir'), @($memCanon, 'MemGodsRoot'))) {
    if ((Test-PathInside $pair[0] $backupCanon) -or (Test-PathInside $backupCanon $pair[0])) {
        throw "$($pair[1]) target overlaps BackupDir; refusing"
    }
}

# --- 1. manifest + checksum + sentinel + symlink verification (NO writes) ---
$manifestPath = Join-Path $backupCanon 'manifest.json'
if (-not (Test-Path $manifestPath -PathType Leaf)) { throw "manifest.json missing in $BackupDir (partial or foreign backup)" }
$manifestText = [System.IO.File]::ReadAllText($manifestPath)
$sentinels = @('_execution_token', 'execution_token', 'postgres://', 'postgresql://', 'DATABASE_URL', 'Bearer ', 'password=', 'api_key', 'apikey', 'x-api-key')
foreach ($s in $sentinels) {
    if ($manifestText.IndexOf($s, [System.StringComparison]::OrdinalIgnoreCase) -ge 0) {
        throw "manifest contains forbidden sentinel '$s'; refusing to restore"
    }
}
try { $manifest = $manifestText | ConvertFrom-Json } catch { throw "manifest.json is not valid JSON: $($_.Exception.Message)" }
if ([int]$manifest.version -ne 1) { throw "unsupported manifest version '$($manifest.version)' (expected 1)" }
$createdOk = $false
try { $null = [DateTimeOffset]::Parse([string]$manifest.created_at); $createdOk = $true } catch { }
if (-not $createdOk) { throw 'manifest created_at is not a parseable timestamp' }
if ([string]::IsNullOrWhiteSpace([string]$manifest.app_version)) { throw 'manifest app_version missing' }
if ([int]$manifest.schema_version -lt 1) { throw 'manifest schema_version missing/invalid' }
if ($RestoreSchemaVersion -ne 0 -and $RestoreSchemaVersion -ne [int]$manifest.schema_version) {
    throw "-RestoreSchemaVersion $RestoreSchemaVersion does not match manifest schema_version $($manifest.schema_version)"
}
foreach ($field in @('database_dump', 'data_dir', 'mem_gods_root')) {
    $rel = [string]$manifest.$field
    if ([string]::IsNullOrWhiteSpace($rel) -or $rel -match '(^|[/\\])\.\.([/\\]|$)' -or [System.IO.Path]::IsPathRooted($rel)) {
        throw "manifest field $field is not a safe relative path: '$rel'"
    }
    $resolved = Get-CanonicalPath (Join-Path $backupCanon $rel)
    if (-not (Test-PathInside $resolved $backupCanon)) { throw "manifest field $field escapes BackupDir" }
    if ($field -eq 'database_dump' -and -not (Test-Path $resolved -PathType Leaf)) { throw "database dump missing: $rel" }
    if ($field -ne 'database_dump' -and -not (Test-Path $resolved -PathType Container)) { throw "backup subtree missing: $rel" }
}

# Symlink-escape scan over the whole backup.
$allItems = @(Get-ChildItem $backupCanon -Recurse -Force -ErrorAction Stop)
foreach ($item in $allItems) {
    if (($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
        $target = $item.Target
        if ([string]::IsNullOrWhiteSpace([string]$target)) {
            throw "backup contains a symlink whose target cannot be resolved; refusing: $($item.FullName)"
        }
        $targetCanon = Get-CanonicalPath ([string]$target)
        if (-not (Test-PathInside $targetCanon $backupCanon)) {
            throw "backup symlink escapes BackupDir: $($item.FullName) -> $targetCanon"
        }
    }
}

# Checksum recompute: sets must match exactly (no missing/extra files).
$expected = @{}
foreach ($c in @($manifest.checksums)) {
    $p = ([string]$c.path).Replace('\', '/')
    if ($expected.ContainsKey($p)) { throw "duplicate checksum entry for $p" }
    $expected[$p] = $c
}
$actualFiles = @(Get-ChildItem $backupCanon -Recurse -File -Force |
    Where-Object { $_.FullName -ne $manifestPath })
if ($actualFiles.Count -ne $expected.Count) {
    throw "checksum file-count mismatch (manifest $($expected.Count) vs disk $($actualFiles.Count)); refusing before any wipe"
}
foreach ($f in $actualFiles) {
    $rel = $f.FullName.Substring($backupCanon.Length).TrimStart('\').Replace('\', '/')
    if (-not $expected.ContainsKey($rel)) { throw "untracked file in backup (not in manifest): $rel; refusing" }
    $entry = $expected[$rel]
    if ([int64]$entry.size -ne $f.Length) { throw "size mismatch for $rel; refusing before any wipe" }
    $hash = (Get-FileHash -LiteralPath $f.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($hash -ne ([string]$entry.sha256).ToLowerInvariant()) {
        throw "SHA-256 mismatch for $rel; refusing before any wipe"
    }
}
Write-Host "manifest verified: version=1 schema_version=$($manifest.schema_version) app_version=$($manifest.app_version) files=$($actualFiles.Count)"

# --- 2. stopped check ---------------------------------------------------------
if ($RequireStopped) { Assert-Stopped -Port $ApiPort }

# --- 2b. preflight: tools/container/server/smoke BEFORE any wipe ----------------
$needApi = $RunMigrations -or $doSmoke
if (-not [string]::IsNullOrWhiteSpace($Container)) {
    # Explicit -Container wins (even when local tools exist) and is
    # validated now — no silent fallback after destructive steps.
    if (-not (Get-Command docker -ErrorAction SilentlyContinue)) { throw 'docker is required when -Container is used (preflight)' }
    docker inspect $Container *> $null
    if ($LASTEXITCODE -ne 0) { throw "container '$Container' not found (preflight)" }
    $null = docker exec $Container pg_restore --version 2>&1
    if ($LASTEXITCODE -ne 0) { throw "container '$Container' has no working pg_restore (preflight)" }
    $null = docker exec $Container psql --version 2>&1
    if ($LASTEXITCODE -ne 0) { throw "container '$Container' has no working psql (preflight)" }
    $script:UseContainer = $true
    $script:Container = $Container
} else {
    $hasLocal = (Get-Command psql -ErrorAction SilentlyContinue) -and (Get-Command pg_restore -ErrorAction SilentlyContinue)
    if (-not $hasLocal) {
        throw 'psql/pg_restore not found on PATH and no -Container given (preflight); install PostgreSQL tools or pass -Container <postgres container>'
    }
    $script:UseContainer = $false
    $script:Container = ''
}
if ($needApi) {
    if ([string]::IsNullOrWhiteSpace($ServerExe)) { $ServerExe = Join-Path $repoRoot 'target\debug\ishtar-server.exe' }
    if (-not (Test-Path $ServerExe)) { throw "server binary not found at $ServerExe (preflight); build first: cargo build -p ishtar-server" }
    if ([string]::IsNullOrWhiteSpace($MemGodsSidecar)) { $MemGodsSidecar = Join-Path $repoRoot 'integrations\mem-gods\sidecar.py' }
    if (-not (Test-Path $MemGodsSidecar)) { throw "Mem_Gods sidecar not found at $MemGodsSidecar (preflight)" }
    if ($doSmoke -and -not (Test-Path $smokePs1)) { throw "smoke script not found: $smokePs1 (preflight)" }
}
Write-Host "preflight ok: pg-tools=$(if ($script:UseContainer) { "container $Container" } else { 'local' }) api=$(if ($needApi) { 'required+present' } else { 'not required' })"

# --- 3. wipe/create targets -----------------------------------------------------
foreach ($pair in @(@($dataCanon, 'DataDir'), @($memCanon, 'MemGodsRoot'))) {
    $target = $pair[0]; $label = $pair[1]
    if (Test-Path $target) {
        $nonEmpty = @(Get-ChildItem -LiteralPath $target -Force).Count -gt 0
        if ($nonEmpty) {
            if (-not $Wipe) { throw "$label target exists and is non-empty; pass -Wipe to replace it (scratch-checked): $target" }
            # Re-run protection checks immediately before deletion.
            $hit = Test-ProtectedTarget -Canon $target
            if ($hit) { throw "refusing to wipe protected path '$hit'" }
            if ($ScratchOnly -and -not (Test-PathInside $target $scratchCanon)) { throw "refusing to wipe outside ScratchRoot: $target" }
            if ($target.Equals($backupCanon, [System.StringComparison]::OrdinalIgnoreCase)) { throw 'refusing to wipe BackupDir itself' }
            Write-Host "wiping $label target $target"
            Remove-Item -LiteralPath $target -Recurse -Force
        }
    }
    New-Item -ItemType Directory -Force -Path $target | Out-Null
}

# --- 4. database drop/create + pg_restore ---------------------------------------
# Tool mode was resolved and validated in the preflight (step 2b):
# $script:UseContainer / $script:Container are authoritative here.

$null = Invoke-AdminPsql -Sql "DROP DATABASE IF EXISTS `"$($pg.Db)`" WITH (FORCE)"
$null = Invoke-AdminPsql -Sql "CREATE DATABASE `"$($pg.Db)`""
Write-Host "database $($pg.Db) recreated empty"

$dumpFull = Join-Path $backupCanon ([string]$manifest.database_dump)
if ($script:UseContainer) {
    $inPath = '/tmp/ishtar-ext07-restore.dump'
    docker cp $dumpFull "${Container}:$inPath" | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'docker cp of database dump into container failed' }
    $out = docker exec $Container pg_restore -U $pg.User -d $pg.Db $inPath 2>&1
    $code = $LASTEXITCODE
    docker exec $Container rm -f $inPath | Out-Null
    if ($code -ne 0) { throw "pg_restore (container) failed: $out" }
} else {
    $out = pg_restore -d $script:EffectiveDatabaseUrl $dumpFull 2>&1
    if ($LASTEXITCODE -ne 0) { throw "pg_restore failed: $out" }
}
Write-Host 'database restored from dump'

# --- 5. file trees ----------------------------------------------------------------
$dataSrc = Join-Path $backupCanon ([string]$manifest.data_dir)
$memSrc = Join-Path $backupCanon ([string]$manifest.mem_gods_root)
$dataFiles = Copy-TreeContents -Source $dataSrc -Destination $dataCanon
$memFiles = Copy-TreeContents -Source $memSrc -Destination $memCanon
Write-Host "copied data-dir ($dataFiles files) and mem-gods-db-root ($memFiles files)"

# --- 6. API start: migrations-to-recorded + approval recovery + smoke -------------
$needApi = $RunMigrations -or $doSmoke
$apiProc = $null
$envNames = @('DATABASE_URL', 'ISHTAR_AUTH_TOKEN', 'ISHTAR_ENV', 'ISHTAR_BIND_ADDR', 'ISHTAR_RUN_MIGRATIONS', 'ISHTAR_DATA_DIR', 'OPENCODE_BASE_URL', 'MEM_GODS_DB_ROOT', 'MEM_GODS_PYTHON', 'MEM_GODS_SIDECAR', 'MEM_GODS_TIMEOUT_MS', 'MEM_GODS_RECALL_TIMEOUT_MS')
$savedEnv = @{}
foreach ($n in $envNames) { $savedEnv[$n] = [Environment]::GetEnvironmentVariable($n, 'Process') }
$workDir = Join-Path ([System.IO.Path]::GetTempPath()) ("ishtar-restore-" + [Guid]::NewGuid().ToString('N').Substring(0, 8))
try {
    if ($needApi) {
        if ([string]::IsNullOrWhiteSpace($ServerExe)) { $ServerExe = Join-Path $repoRoot 'target\debug\ishtar-server.exe' }
        if (-not (Test-Path $ServerExe)) { throw "server binary not found at $ServerExe; build first: cargo build -p ishtar-server" }
        if ([string]::IsNullOrWhiteSpace($MemGodsSidecar)) { $MemGodsSidecar = Join-Path $repoRoot 'integrations\mem-gods\sidecar.py' }
        $tokenEff = $AuthToken
        if ([string]::IsNullOrWhiteSpace($tokenEff)) { $tokenEff = 'restore-' + [Guid]::NewGuid().ToString('N') }
        $script:TokenEff = $tokenEff

        $env:DATABASE_URL = $script:EffectiveDatabaseUrl
        $env:ISHTAR_AUTH_TOKEN = $tokenEff
        $env:ISHTAR_ENV = 'dev'
        $env:ISHTAR_BIND_ADDR = "127.0.0.1:$ApiPort"
        $env:ISHTAR_RUN_MIGRATIONS = if ($RunMigrations) { 'true' } else { 'false' }
        $env:ISHTAR_DATA_DIR = $dataCanon
        $env:OPENCODE_BASE_URL = if ($env:OPENCODE_BASE_URL) { $env:OPENCODE_BASE_URL } else { 'http://127.0.0.1:9' }
        $env:MEM_GODS_DB_ROOT = $memCanon
        if (-not $env:MEM_GODS_PYTHON) { $env:MEM_GODS_PYTHON = 'python' }
        $env:MEM_GODS_SIDECAR = $MemGodsSidecar
        $env:MEM_GODS_TIMEOUT_MS = '15000'
        $env:MEM_GODS_RECALL_TIMEOUT_MS = '5000'

        New-Item -ItemType Directory -Force -Path $workDir | Out-Null
        $apiProc = Start-Process -FilePath $ServerExe -WorkingDirectory $repoRoot `
            -RedirectStandardOutput (Join-Path $workDir 'api.out.log') `
            -RedirectStandardError (Join-Path $workDir 'api.err.log') -PassThru
        $actualName = (Get-Process -Id $apiProc.Id -ErrorAction SilentlyContinue).ProcessName
        if ($actualName -ne 'ishtar-server') { throw "started pid $($apiProc.Id) is '$actualName', expected 'ishtar-server'" }

        try { Add-Type -AssemblyName System.Net.Http -ErrorAction Stop } catch { }
        $deadline = (Get-Date).AddSeconds(180)
        $healthy = $false
        while ((Get-Date) -lt $deadline -and -not $healthy) {
            try {
                $hc = New-Object System.Net.Http.HttpClient
                $hc.Timeout = [TimeSpan]::FromSeconds(3)
                try {
                    $hr = $hc.GetAsync("http://127.0.0.1:$ApiPort/api/v1/health").GetAwaiter().GetResult()
                    $healthy = ([int]$hr.StatusCode -eq 200)
                } finally { $hc.Dispose() }
            } catch { }
            if (-not $healthy) { Start-Sleep -Milliseconds 500 }
        }
        if (-not $healthy) {
            $errText = if (Test-Path (Join-Path $workDir 'api.err.log')) { Get-Content (Join-Path $workDir 'api.err.log') -Raw } else { '' }
            throw "restored API did not become healthy; stderr=[$errText]"
        }
        Write-Host 'restored API healthy (restart approval recovery ran at startup)'

        if ($RunMigrations) {
            $actualSchemaRaw = Invoke-TargetPsqlScalar -Sql 'SELECT coalesce(max(version), 0) FROM _sqlx_migrations'
            if ($actualSchemaRaw -notmatch '^\d+$') { throw "could not read _sqlx_migrations after migrations: '$actualSchemaRaw'" }
            if ([int]$actualSchemaRaw -ne [int]$manifest.schema_version) {
                throw "schema_version after migrations ($actualSchemaRaw) != recorded ($($manifest.schema_version)); restore with the matching app version"
            }
            Write-Host "migrations verified at recorded schema_version=$($manifest.schema_version)"
        }

        if ($doSmoke) {
            if (-not (Test-Path $smokePs1)) { throw "smoke script not found: $smokePs1" }
            $smokeArgs = @{
                BaseUrl = "http://127.0.0.1:$ApiPort"
                Token   = $tokenEff
            }
            if ($ExpectedProjectId) { $smokeArgs['ExpectedProjectId'] = $ExpectedProjectId }
            if ($ExpectedArtifactId) { $smokeArgs['ExpectedArtifactId'] = $ExpectedArtifactId }
            if ($ExpectedArtifactText -ne '') { $smokeArgs['ExpectedArtifactText'] = $ExpectedArtifactText }
            if ($ExpectedScheduleId) { $smokeArgs['ExpectedScheduleId'] = $ExpectedScheduleId; $smokeArgs['RunSchedule'] = $true }
            if ($MemoryScope) { $smokeArgs['MemoryScope'] = $MemoryScope }
            if ($MemoryQuery) { $smokeArgs['MemoryQuery'] = $MemoryQuery }
            if ($ExpectedMemoryId) { $smokeArgs['ExpectedMemoryId'] = $ExpectedMemoryId }
            try {
                & $smokePs1 @smokeArgs
            } catch { throw "post-restore smoke failed: $($_.Exception.Message)" }
        }
    }
}
finally {
    if ($apiProc) {
        $p = Get-Process -Id $apiProc.Id -ErrorAction SilentlyContinue
        if ($p -and $p.ProcessName -eq 'ishtar-server') {
            $null = taskkill /PID $apiProc.Id /T /F 2>$null
            try { $apiProc.WaitForExit(10000) | Out-Null } catch { }
        } elseif ($p) {
            Write-Warning "not stopping pid $($apiProc.Id): process is '$($p.ProcessName)', not ishtar-server"
        }
    }
    if (Test-Path $workDir) { Remove-Item $workDir -Recurse -Force -ErrorAction SilentlyContinue }
    foreach ($n in $envNames) { [Environment]::SetEnvironmentVariable($n, $savedEnv[$n], 'Process') }
}

Write-Host "RESTORE COMPLETE: schema_version=$($manifest.schema_version) app_version=$($manifest.app_version) data=$dataCanon mem=$memCanon"
