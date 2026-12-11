<#
.SYNOPSIS
    Start the local ISHTAR development stack.

.DESCRIPTION
    - Ensures PostgreSQL is reachable, starting Docker Desktop and Docker Compose if needed.
    - Ensures `.env` exists (delegates to init-dev.ps1 when missing).
    - Builds once, then launches hidden API + Vite web processes without extra terminals.
    - Prints the local web URL with the bearer token pre-seeded.

.EXAMPLE
    ./scripts/dev.ps1
    ./scripts/dev.ps1 -SkipPostgres   # assume Postgres is already running
#>

[CmdletBinding()]
param(
    # Skip the Postgres reachability check / auto-start.
    [switch]$SkipPostgres,

    # Keep an in-memory OpenCode token injected by the ishtar launcher.
    [switch]$PreserveOpenCodeAuthToken,

    # Keep an in-memory OpenCode base URL injected by the ishtar launcher.
    [switch]$PreserveOpenCodeBaseUrl
)

$ErrorActionPreference = 'Stop'

$repoRoot = Split-Path -Parent $PSScriptRoot
$composeFile = Join-Path $repoRoot 'infrastructure/docker-compose.yml'
$envFile = Join-Path $repoRoot '.env'

function Start-HiddenProcess {
    param(
        [Parameter(Mandatory = $true)]
        [string]$FilePath,
        [string[]]$Arguments = @(),
        [string]$WorkingDirectory = (Get-Location).Path
    )

    $startProcessArgs = @{
        FilePath = $FilePath
        WorkingDirectory = $WorkingDirectory
        WindowStyle = 'Hidden'
        PassThru = $true
    }
    if ($Arguments -and $Arguments.Count -gt 0) { $startProcessArgs['ArgumentList'] = $Arguments }

    Start-Process @startProcessArgs
}

function Find-DockerDesktop {
    param([string[]]$Candidates)

    if (-not $Candidates) {
        $programFiles = [Environment]::GetFolderPath('ProgramFiles')
        $programFilesX86 = [Environment]::GetFolderPath('ProgramFilesX86')
        $localAppData = [Environment]::GetFolderPath('LocalApplicationData')
        $Candidates = @(
            (Join-Path $programFiles 'Docker\Docker\Docker Desktop.exe'),
            (Join-Path $programFilesX86 'Docker\Docker\Docker Desktop.exe'),
            (Join-Path $localAppData 'Docker\Docker\Docker Desktop.exe')
        )
    }

    foreach ($candidate in $Candidates) {
        if ($candidate -and (Test-Path -LiteralPath $candidate)) { return $candidate }
    }
    return $null
}

function Test-DockerDaemon {
    $previousErrorActionPreference = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & docker info *> $null
        return $LASTEXITCODE -eq 0
    }
    catch { return $false }
    finally { $ErrorActionPreference = $previousErrorActionPreference }
}

function Start-DockerDesktopIfAvailable {
    if (Test-DockerDaemon) { return }

    $dockerDesktop = Find-DockerDesktop
    if (-not $dockerDesktop) {
        throw 'Docker daemon is not running. Start Docker Desktop or start PostgreSQL 16 manually.'
    }

    Write-Host 'Starting Docker Desktop...'
    Start-Process -FilePath $dockerDesktop
    $deadline = (Get-Date).AddSeconds(90)
    while ((Get-Date) -lt $deadline) {
        if (Test-DockerDaemon) { return }
        Start-Sleep -Seconds 2
    }
    throw 'Docker Desktop did not become ready within 90 seconds.'
}

function Invoke-Native {
    param(
        [Parameter(Mandatory = $true)]
        [string]$FilePath,
        [string[]]$Arguments = @(),
        [string]$Failure = 'Native command failed.'
    )

    $previousErrorActionPreference = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        $output = @(& $FilePath @Arguments 2>&1)
        $exitCode = $LASTEXITCODE
        if ($null -eq $exitCode) { $exitCode = 0 }
        if ($exitCode -ne 0) {
            if ($output.Count -gt 0) {
                $output | ForEach-Object { Write-Output $_.ToString() }
            }
            throw "$Failure (exit code $exitCode)"
        }
    }
    finally {
        $ErrorActionPreference = $previousErrorActionPreference
    }
}

function Test-Port {
    param(
        [string]$ComputerName = '127.0.0.1',
        [int]$Port = 5432,
        [int]$TimeoutMs = 1000
    )
    $client = New-Object System.Net.Sockets.TcpClient
    try {
        $iar = $client.BeginConnect($ComputerName, $Port, $null, $null)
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

# 1. PostgreSQL.
if (-not $SkipPostgres) {
    if (Test-Port -Port 5432) {
        Write-Host 'PostgreSQL is already reachable on 127.0.0.1:5432'
    }
    else {
        if (-not (Get-Command docker -ErrorAction SilentlyContinue)) {
            throw "PostgreSQL is not reachable on 5432 and docker is not installed. Start PostgreSQL 16 manually or install Docker Desktop."
        }
        Start-DockerDesktopIfAvailable
        Write-Host 'Starting PostgreSQL via Docker Compose...'
        Invoke-Native `
            -FilePath 'docker' `
            -Arguments @('compose', '-f', $composeFile, 'up', '-d', 'postgres') `
            -Failure 'docker compose up -d postgres failed.'

        $deadline = (Get-Date).AddSeconds(90)
        while ((Get-Date) -lt $deadline) {
            if (Test-Port -Port 5432) { break }
            Start-Sleep -Seconds 2
        }
        if (-not (Test-Port -Port 5432)) {
            throw 'PostgreSQL did not become reachable on 5432 within 90 seconds'
        }
        Write-Host 'PostgreSQL is ready on 127.0.0.1:5432'
    }
}

# 2. Ensure `.env` (and therefore the bearer token) exists.
if (-not (Test-Path $envFile)) {
    Write-Host '.env not found; running init-dev.ps1...'
    & (Join-Path $PSScriptRoot 'init-dev.ps1')
}

# 3. Load `.env` into this process so child windows inherit it.
$token = $null
foreach ($line in Get-Content -LiteralPath $envFile) {
    $trimmed = $line.Trim()
    if ($trimmed.Length -eq 0 -or $trimmed.StartsWith('#')) { continue }
    $split = $trimmed.Split('=', 2)
    if ($split.Count -ne 2) { continue }
    $key = $split[0].Trim()
    $value = $split[1].Trim()
    if ($PreserveOpenCodeAuthToken -and $key -eq 'OPENCODE_AUTH_TOKEN' -and
        -not [string]::IsNullOrWhiteSpace([Environment]::GetEnvironmentVariable('OPENCODE_AUTH_TOKEN', 'Process'))) {
        continue
    }
    if ($PreserveOpenCodeBaseUrl -and $key -eq 'OPENCODE_BASE_URL' -and
        -not [string]::IsNullOrWhiteSpace([Environment]::GetEnvironmentVariable('OPENCODE_BASE_URL', 'Process')) -and
        [Environment]::GetEnvironmentVariable('OPENCODE_BASE_URL', 'Process') -ne $value) {
        continue
    }
    Set-Item -Path "Env:$key" -Value $value
    if ($key -eq 'ISHTAR_AUTH_TOKEN') { $token = $value }
}

if ([string]::IsNullOrWhiteSpace($token)) {
    throw "ISHTAR_AUTH_TOKEN is empty in .env. Run ./scripts/init-dev.ps1."
}

# 4. Build once, then launch hidden API and web processes (no extra terminals).
Invoke-Native `
    -FilePath 'cargo' `
    -Arguments @('build', '-p', 'ishtar-server', '-p', 'ishtar-worker') `
    -Failure 'Rust build failed.'

$cargoTargetDir = [Environment]::GetEnvironmentVariable('CARGO_TARGET_DIR', 'Process')
if ([string]::IsNullOrWhiteSpace($cargoTargetDir)) {
    $cargoTargetDir = Join-Path $repoRoot 'target'
}
elseif (-not [IO.Path]::IsPathRooted($cargoTargetDir)) {
    $cargoTargetDir = Join-Path $repoRoot $cargoTargetDir
}
$serverBinary = Join-Path $cargoTargetDir 'debug\ishtar-server.exe'
if (-not (Test-Path -LiteralPath $serverBinary)) { throw 'Built API binary was not found.' }

$apiProcess = Start-HiddenProcess `
    -FilePath $serverBinary `
    -WorkingDirectory $repoRoot

$pnpm = (Get-Command pnpm -ErrorAction Stop).Source
$pnpmDir = Split-Path -Parent $pnpm
$pnpmExtension = [IO.Path]::GetExtension($pnpm).ToLowerInvariant()
$webArguments = @('--filter', 'web', 'dev')
$pnpmCmd = Join-Path $pnpmDir 'pnpm.cmd'

if ($pnpmExtension -eq '.cmd' -or $pnpmExtension -eq '.exe') {
    $webProcess = Start-HiddenProcess -FilePath $pnpm -Arguments $webArguments -WorkingDirectory $repoRoot
}
elseif ($pnpmExtension -eq '.ps1' -and (Test-Path -LiteralPath $pnpmCmd)) {
    $webProcess = Start-HiddenProcess -FilePath $pnpmCmd -Arguments $webArguments -WorkingDirectory $repoRoot
}
elseif ($pnpmExtension -eq '.ps1') {
    $pnpmArguments = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $pnpm) + $webArguments
    $webProcess = Start-HiddenProcess -FilePath 'powershell' -Arguments $pnpmArguments -WorkingDirectory $repoRoot
}
else {
    $webProcess = Start-HiddenProcess -FilePath $pnpm -Arguments $webArguments -WorkingDirectory $repoRoot
}

Write-Host ''
Write-Host 'ISHTAR development stack starting in hidden background processes:'
Write-Host "  API  PID $($apiProcess.Id)"
Write-Host "  Web  PID $($webProcess.Id)"
Write-Host ''
Write-Host 'When both are ready, open:'
Write-Host "  http://localhost:5173/?token=$token"
Write-Host ''
Write-Host 'No separate API or web terminal was opened.'
