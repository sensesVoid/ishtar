<#
.SYNOPSIS
    EXT-07 backup: consistent custom-format pg_dump + ISHTAR_DATA_DIR and
    MEM_GODS_DB_ROOT snapshots + a SHA-256 manifest.

.DESCRIPTION
    Consistent order (local v1): verify the API/worker are stopped
    (-RequireStopped) or explicitly accept the risk (-AllowRunning
    -MaintenanceConfirm), pg_dump --format=custom to database.dump,
    copy the data/mem trees, then write manifest.json LAST with
    per-file SHA-256 + size checksums (manifest.json itself excluded).
    A partial backup has no manifest and restore.ps1 refuses it.

    PostgreSQL tools: uses local pg_dump/psql when present, otherwise
    -Container <postgres:16 container> via docker exec/docker cp.
    The database URL is read from -DatabaseUrl (default
    $env:DATABASE_URL) and is never printed or written anywhere.

    -BackupDir must be new or empty; an existing non-empty dir is
    refused (no overwriting a previous backup). Retention: with
    -ApplyRetention, when BackupDir sits under a `daily` or `weekly`
    parent directory, sibling backup dirs (those containing a
    manifest.json) are pruned to the newest -RetentionDaily (default
    7) / -RetentionWeekly (default 4) by last-write time.

    Symlinks: any symlinked path component inside a source tree fails
    the backup closed (no escaping copies).

    Exit behaviour: throws on failure (non-zero when run via -File);
    never calls `exit` so it is safe to invoke with `&` from a drill.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$BackupDir,
    [string]$DatabaseUrl = $env:DATABASE_URL,
    [string]$DataDir = $env:ISHTAR_DATA_DIR,
    [string]$MemGodsRoot = $env:MEM_GODS_DB_ROOT,
    [int]$RetentionDaily = 7,
    [int]$RetentionWeekly = 4,
    [switch]$ApplyRetention,
    [string]$AppVersion = '',
    [int]$SchemaVersion = 0,
    [switch]$MaintenanceConfirm,
    [switch]$RequireStopped,
    [switch]$AllowRunning,
    [string]$Container = '',
    [int]$ApiPort = 3001
)

$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent $PSScriptRoot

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
        throw "ishtar processes are running ($((@($running | ForEach-Object { "$($_.ProcessName)#$($_.Id)" }) -join ', '))); stop API+worker or pass -AllowRunning -MaintenanceConfirm"
    }
    if ($Port -gt 0) {
        $client = New-Object System.Net.Sockets.TcpClient
        try {
            $iar = $client.BeginConnect('127.0.0.1', $Port, $null, $null)
            if ($iar.AsyncWaitHandle.WaitOne(400)) {
                $client.EndConnect($iar)
                throw "port $Port is accepting connections (API still up?); stop the API or pass -AllowRunning -MaintenanceConfirm"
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

function Invoke-PsqlScalar {
    param([Parameter(Mandatory)][string]$Sql)
    if ($script:UseContainer) {
        $out = docker exec $script:Container psql -q -U $script:PgUser -d $script:PgDb -t -A -c $Sql 2>&1
        if ($LASTEXITCODE -ne 0) { throw "schema-version psql (container) failed: $out" }
    } else {
        $out = psql $DatabaseUrl -t -A -c $Sql 2>&1
        if ($LASTEXITCODE -ne 0) { throw "schema-version psql failed: $out" }
    }
    return (($out | Out-String).Trim())
}

function Assert-NoSymlinkComponents {
    param(
        [Parameter(Mandatory)][string]$SourceRootCanon,
        [Parameter(Mandatory)][IO.FileSystemInfo]$Item
    )
    $current = $Item.FullName
    $rootLen = $SourceRootCanon.TrimEnd('\').Length
    while ($current.Length -gt $rootLen) {
        $info = Get-Item -LiteralPath $current -Force
        if (($info.Attributes -band [IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "refusing to snapshot symlinked path inside source tree: $($Item.FullName)"
        }
        $parent = Split-Path -Parent $current
        if ($parent -eq $current) { break }
        $current = $parent
    }
}

function Copy-TreeSafe {
    param(
        [Parameter(Mandatory)][string]$Source,
        [Parameter(Mandatory)][string]$Destination
    )
    $srcCanon = Get-CanonicalPath $Source
    $dstCanon = Get-CanonicalPath $Destination
    if (Test-PathInside $dstCanon $srcCanon) { throw "copy destination $Destination is inside source $Source" }
    New-Item -ItemType Directory -Force -Path $Destination | Out-Null
    $dirs = @(Get-ChildItem $Source -Recurse -Directory -Force -ErrorAction Stop)
    foreach ($d in $dirs) {
        Assert-NoSymlinkComponents -SourceRootCanon $srcCanon -Item $d
        $rel = $d.FullName.Substring($srcCanon.Length).TrimStart('\')
        New-Item -ItemType Directory -Force -Path (Join-Path $Destination $rel) | Out-Null
    }
    $files = @(Get-ChildItem $Source -Recurse -File -Force -ErrorAction Stop)
    foreach ($f in $files) {
        Assert-NoSymlinkComponents -SourceRootCanon $srcCanon -Item $f
        $rel = $f.FullName.Substring($srcCanon.Length).TrimStart('\')
        $target = Join-Path $Destination $rel
        $targetDir = Split-Path -Parent $target
        if (-not (Test-Path $targetDir)) { New-Item -ItemType Directory -Force -Path $targetDir | Out-Null }
        Copy-Item -LiteralPath $f.FullName -Destination $target -Force
    }
    return $files.Count
}

# --- validation (fail closed) -------------------------------------------
if ([string]::IsNullOrWhiteSpace($DatabaseUrl)) { throw 'DatabaseUrl is required (pass -DatabaseUrl or set DATABASE_URL)' }
if ([string]::IsNullOrWhiteSpace($DataDir)) { throw 'DataDir is required (pass -DataDir or set ISHTAR_DATA_DIR)' }
if ([string]::IsNullOrWhiteSpace($MemGodsRoot)) { throw 'MemGodsRoot is required (pass -MemGodsRoot or set MEM_GODS_DB_ROOT)' }
if ($RequireStopped -and $AllowRunning) { throw '-RequireStopped and -AllowRunning are mutually exclusive' }
if (-not $RequireStopped -and -not $AllowRunning) {
    throw 'pass -RequireStopped (verify API+worker stopped) or -AllowRunning -MaintenanceConfirm (documented inconsistent-snapshot risk)'
}
if ($AllowRunning -and -not $MaintenanceConfirm) { throw '-AllowRunning requires -MaintenanceConfirm' }
if ($RetentionDaily -lt 1 -or $RetentionWeekly -lt 1) { throw 'retention counts must be >= 1' }

$dataCanon = Get-CanonicalPath $DataDir
$memCanon = Get-CanonicalPath $MemGodsRoot
if (-not (Test-Path $dataCanon -PathType Container)) { throw "DataDir does not exist or is not a directory: $DataDir" }
if (-not (Test-Path $memCanon -PathType Container)) { throw "MemGodsRoot does not exist or is not a directory: $MemGodsRoot" }
if ((($dataCanon -eq $memCanon) -or (Test-PathInside $dataCanon $memCanon) -or (Test-PathInside $memCanon $dataCanon))) {
    throw 'DataDir and MemGodsRoot must be separate, non-nested directories'
}

$backupCanon = Get-CanonicalPath $BackupDir
$repoCanon = Get-CanonicalPath $repoRoot
if (Test-PathInside $backupCanon $repoCanon) { throw "BackupDir must not live inside the repo working tree: $BackupDir" }
if ((Test-PathInside $backupCanon $dataCanon) -or (Test-PathInside $backupCanon $memCanon) -or
    (Test-PathInside $dataCanon $backupCanon) -or (Test-PathInside $memCanon $backupCanon)) {
    throw 'BackupDir must not overlap DataDir/MemGodsRoot'
}
if (Test-Path $backupCanon) {
    $existing = @(Get-ChildItem $backupCanon -Force)
    if ($existing.Count -gt 0) { throw "BackupDir already exists and is non-empty; refusing to overwrite: $BackupDir" }
} else {
    New-Item -ItemType Directory -Force -Path $BackupDir | Out-Null
    $backupCanon = Get-CanonicalPath $BackupDir
}

if ($RequireStopped) { Assert-Stopped -Port $ApiPort }

# --- postgres tooling resolution -----------------------------------------
$pg = ConvertFrom-DatabaseUrl $DatabaseUrl
if ($pg.Db -notmatch '^[A-Za-z0-9_]+$') { throw 'database name in DatabaseUrl is not a plain identifier' }
$script:PgUser = $pg.User
$script:PgDb = $pg.Db
$script:UseContainer = $false
$script:Container = $Container
$hasLocal = (Get-Command pg_dump -ErrorAction SilentlyContinue) -and (Get-Command psql -ErrorAction SilentlyContinue)
if (-not $hasLocal) {
    if ([string]::IsNullOrWhiteSpace($Container)) {
        throw 'pg_dump/psql not found on PATH; pass -Container <postgres container> to run them via docker'
    }
    if (-not (Get-Command docker -ErrorAction SilentlyContinue)) { throw 'docker is required when -Container is used' }
    docker inspect $Container *> $null
    if ($LASTEXITCODE -ne 0) { throw "container '$Container' not found" }
    $script:UseContainer = $true
}

# --- 1. database dump (before file copies) --------------------------------
$dumpPath = Join-Path $backupCanon 'database.dump'
if ($script:UseContainer) {
    $inPath = '/tmp/ishtar-ext07-backup.dump'
    $out = docker exec $Container pg_dump -U $pg.User -d $pg.Db -Fc -f $inPath 2>&1
    if ($LASTEXITCODE -ne 0) { throw "pg_dump (container) failed: $out" }
    docker cp "${Container}:$inPath" $dumpPath | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'docker cp of database.dump failed' }
    docker exec $Container rm -f $inPath | Out-Null
} else {
    $out = pg_dump -Fc -f $dumpPath $DatabaseUrl 2>&1
    if ($LASTEXITCODE -ne 0) { throw "pg_dump failed: $out" }
}
if (-not (Test-Path $dumpPath) -or (Get-Item $dumpPath).Length -eq 0) { throw 'database.dump missing or empty after pg_dump' }
Write-Host "database.dump written ($((Get-Item $dumpPath).Length) bytes)"

# --- 2. file tree snapshots ------------------------------------------------
$dataDest = Join-Path $backupCanon 'data-dir'
$memDest = Join-Path $backupCanon 'mem-gods-db-root'
$dataCount = Copy-TreeSafe -Source $dataCanon -Destination $dataDest
$memCount = Copy-TreeSafe -Source $memCanon -Destination $memDest
Write-Host "snapshotted data-dir ($dataCount files) and mem-gods-db-root ($memCount files)"

# --- 3. versions ------------------------------------------------------------
if ([string]::IsNullOrWhiteSpace($AppVersion)) {
    $cargoToml = Get-Content (Join-Path $repoRoot 'apps/api/Cargo.toml') -Raw
    if ($cargoToml -match '(?m)^version\s*=\s*"([^"]+)"') { $AppVersion = $Matches[1] }
    else { $AppVersion = 'unknown' }
    Write-Host "detected app_version $AppVersion from apps/api/Cargo.toml"
}
$detectedSchema = $null
try {
    $raw = Invoke-PsqlScalar -Sql 'SELECT coalesce(max(version), 0) FROM _sqlx_migrations'
    if ($raw -match '^\d+$') { $detectedSchema = [int]$raw }
} catch { Write-Warning "could not detect _sqlx_migrations version: $($_.Exception.Message)" }
if ($null -ne $detectedSchema) {
    if ($SchemaVersion -ne 0 -and $SchemaVersion -ne $detectedSchema) {
        throw "passed -SchemaVersion $SchemaVersion does not match actual _sqlx_migrations max $detectedSchema"
    }
    $SchemaVersion = $detectedSchema
}
if ($SchemaVersion -lt 1) { throw 'schema version unknown: detection failed and no -SchemaVersion passed' }

# --- 4. checksums + manifest (last) ----------------------------------------
$allFiles = @(Get-ChildItem $backupCanon -Recurse -File -Force |
    Where-Object { $_.FullName -ne (Join-Path $backupCanon 'manifest.json') } |
    Sort-Object FullName)
$checksums = @()
foreach ($f in $allFiles) {
    $rel = $f.FullName.Substring($backupCanon.Length).TrimStart('\').Replace('\', '/')
    $hash = (Get-FileHash -LiteralPath $f.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
    $checksums += [pscustomobject][ordered]@{ path = $rel; sha256 = $hash; size = $f.Length }
}

$manifest = [pscustomobject][ordered]@{
    version        = 1
    created_at     = (Get-Date).ToUniversalTime().ToString('o')
    app_version    = $AppVersion
    schema_version = $SchemaVersion
    database_dump  = 'database.dump'
    data_dir       = 'data-dir'
    mem_gods_root  = 'mem-gods-db-root'
    checksums      = $checksums
}
$manifestPath = Join-Path $backupCanon 'manifest.json'
$json = $manifest | ConvertTo-Json -Depth 5
[System.IO.File]::WriteAllText($manifestPath, $json, (New-Object System.Text.UTF8Encoding($false)))
Write-Host "manifest.json written ($($checksums.Count) checksums, schema_version=$SchemaVersion, app_version=$AppVersion)"

# --- 5. retention (opt-in only) ---------------------------------------------
if ($ApplyRetention) {
    $parent = Split-Path -Parent $backupCanon
    $kind = Split-Path -Leaf $parent
    if ($kind -notin @('daily', 'weekly')) {
        Write-Warning "retention requested but BackupDir parent is not named daily/weekly ('$kind'); skipping retention"
    } else {
        $limit = if ($kind -eq 'daily') { $RetentionDaily } else { $RetentionWeekly }
        $parentCanon = Get-CanonicalPath $parent
        $siblings = @(Get-ChildItem $parent -Directory -Force | Where-Object {
            Test-Path (Join-Path $_.FullName 'manifest.json')
        } | Sort-Object LastWriteTime -Descending)
        $idx = 0
        foreach ($sib in $siblings) {
            $idx++
            if ($idx -le $limit) { continue }
            $sibCanon = Get-CanonicalPath $sib.FullName
            if (-not (Test-PathInside $sibCanon $parentCanon) -or $sibCanon.Equals($parentCanon, [System.StringComparison]::OrdinalIgnoreCase)) {
                throw "refusing to prune unexpected path $sibCanon"
            }
            Write-Host "retention: pruning $($sib.Name) (keeping newest $limit $kind backups)"
            Remove-Item -LiteralPath $sibCanon -Recurse -Force
        }
    }
}

Write-Host "BACKUP COMPLETE: $backupCanon"
