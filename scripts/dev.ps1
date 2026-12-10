<#
.SYNOPSIS
    Start the local ISHTAR development stack.

.DESCRIPTION
    - Ensures PostgreSQL is reachable, starting it with Docker Compose if needed.
    - Ensures `.env` exists (delegates to init-dev.ps1 when missing).
    - Launches the Rust API (`cargo run -p ishtar-server`) and the Vite web shell
      (`pnpm --filter web dev`) each in its own PowerShell window.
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
        Write-Host 'Starting PostgreSQL via Docker Compose...'
        docker compose -f $composeFile up -d postgres
        if ($LASTEXITCODE -ne 0) {
            throw "docker compose up -d postgres failed with exit code $LASTEXITCODE"
        }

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

# 4. Launch the API and web shell in separate windows.
$apiWindow = Start-Process -FilePath 'powershell' `
    -ArgumentList '-NoExit', '-Command', 'cargo run -p ishtar-server' `
    -WorkingDirectory $repoRoot -PassThru

$webWindow = Start-Process -FilePath 'powershell' `
    -ArgumentList '-NoExit', '-Command', 'pnpm --filter web dev' `
    -WorkingDirectory $repoRoot -PassThru

Write-Host ''
Write-Host 'ISHTAR development stack starting:'
Write-Host "  API  (cargo run -p ishtar-server)  window PID $($apiWindow.Id)"
Write-Host "  Web  (pnpm --filter web dev)       window PID $($webWindow.Id)"
Write-Host ''
Write-Host 'When both are ready, open:'
Write-Host "  http://localhost:5173/?token=$token"
Write-Host ''
Write-Host 'Stop each service with Ctrl+C in its window.'