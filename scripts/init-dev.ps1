<#
.SYNOPSIS
    Prepare a local ISHTAR development environment.

.DESCRIPTION
    - Copies `.env.example` to `.env` when `.env` does not yet exist.
    - Generates a random ISHTAR_AUTH_TOKEN and ISHTAR_MASTER_KEY when they are
      missing or still blank in `.env`.
    - Prints the effective bearer token so it can be pasted into the web shell
      (`http://localhost:5173/?token=...`).

    The script is idempotent: existing, non-blank secrets are preserved.

.EXAMPLE
    ./scripts/init-dev.ps1
#>

[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'

# Resolve the repository root from this script's location (scripts/..).
$repoRoot = Split-Path -Parent $PSScriptRoot
$envFile = Join-Path $repoRoot '.env'
$exampleFile = Join-Path $repoRoot '.env.example'

function New-RandomHex {
    param([int]$Bytes = 32)
    # RandomNumberGenerator.Create + GetBytes works on Windows PowerShell 5.1
    # (.NET Framework) and PowerShell 7+ alike.
    $rng = [System.Security.Cryptography.RandomNumberGenerator]::Create()
    try {
        $buffer = New-Object byte[] $Bytes
        $rng.GetBytes($buffer)
        return (($buffer | ForEach-Object { $_.ToString('x2') }) -join '')
    }
    finally {
        $rng.Dispose()
    }
}

# 1. Seed `.env` from the example if needed.
if (-not (Test-Path $envFile)) {
    if (-not (Test-Path $exampleFile)) {
        throw "Neither .env nor .env.example exists in $repoRoot"
    }
    Copy-Item $exampleFile $envFile
    Write-Host "Created .env from .env.example"
}

# 2. Read the current lines so we can fill blanks in place.
$lines = Get-Content -LiteralPath $envFile

function Get-EnvValue {
    param([string[]]$Lines, [string]$Key)
    $prefix = "$Key="
    foreach ($line in $Lines) {
        if ($line.StartsWith($prefix)) {
            return $line.Substring($prefix.Length).Trim()
        }
    }
    return $null
}

function Set-EnvValue {
    param([string[]]$Lines, [string]$Key, [string]$Value)
    $prefix = "$Key="
    $found = $false
    for ($i = 0; $i -lt $Lines.Count; $i++) {
        if ($Lines[$i].StartsWith($prefix)) {
            $Lines[$i] = "$prefix$Value"
            $found = $true
        }
    }
    if (-not $found) {
        $Lines += "$prefix$Value"
    }
    return $Lines
}

$generated = $false

$authToken = Get-EnvValue -Lines $lines -Key 'ISHTAR_AUTH_TOKEN'
if ([string]::IsNullOrWhiteSpace($authToken)) {
    $authToken = New-RandomHex -Bytes 32
    $lines = Set-EnvValue -Lines $lines -Key 'ISHTAR_AUTH_TOKEN' -Value $authToken
    $generated = $true
    Write-Host "Generated ISHTAR_AUTH_TOKEN"
}

$masterKey = Get-EnvValue -Lines $lines -Key 'ISHTAR_MASTER_KEY'
if ([string]::IsNullOrWhiteSpace($masterKey)) {
    $masterKey = New-RandomHex -Bytes 32
    $lines = Set-EnvValue -Lines $lines -Key 'ISHTAR_MASTER_KEY' -Value $masterKey
    $generated = $true
    Write-Host "Generated ISHTAR_MASTER_KEY"
}

# 3. Persist only when something changed.
if ($generated) {
    Set-Content -LiteralPath $envFile -Value $lines -Encoding UTF8
    Write-Host "Wrote secrets to .env"
}
else {
    Write-Host "Secrets already present in .env; nothing to generate"
}

Write-Host ''
Write-Host 'ISHTAR development environment is ready.'
Write-Host "  .env: $envFile"
Write-Host ''
Write-Host 'Local bearer token (ISHTAR_AUTH_TOKEN):'
Write-Host "  $authToken"
Write-Host ''
Write-Host 'Open the web shell with this token:'
Write-Host "  http://localhost:5173/?token=$authToken"