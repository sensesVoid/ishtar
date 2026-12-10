$ErrorActionPreference = 'Stop'

$repoRoot = Split-Path -Parent $PSScriptRoot
$envFile = Join-Path $repoRoot '.env'
$webUrl = 'http://localhost:5173'
$apiHealthUrl = 'http://127.0.0.1:3001/api/v1/health'
$defaultOpenCodeBaseUrl = 'http://127.0.0.1:4096'

$showHelp = $false
$webMode = $false
$desktopMode = $false

function Write-IshtarHelp {
    Write-Output @'
ISHTAR launcher

Usage:
  ishtar
  ishtar --web
  ishtar --desktop
  ishtar --dekstop      Alias for --desktop
  ishtar --help

Launches frontend, API, PostgreSQL, OpenCode, and Mem_Gods when needed.
Opens the web app. --desktop uses a standalone Edge/Chrome app window when
available, otherwise it uses the normal browser.
'@
}

foreach ($argument in @($args)) {
    switch -Regex ($argument.ToLowerInvariant()) {
        '^(--help|-h|-help|/\?)$' { $showHelp = $true; break }
        '^(--web|-web)$' { $webMode = $true; break }
        '^(--desktop|--dekstop|-desktop|-dekstop)$' { $desktopMode = $true; break }
        default {
            Write-Error 'Unknown option.'
            Write-IshtarHelp
            exit 1
        }
    }
}

if ($webMode -and $desktopMode) {
    Write-Error '`ishtar --web` and `ishtar --desktop` cannot be used together.'
    Write-IshtarHelp
    exit 1
}

if ($showHelp) {
    Write-IshtarHelp
    return
}

function Test-Url {
    param([string]$Uri)
    try {
        $response = Invoke-WebRequest -UseBasicParsing -Uri $Uri -TimeoutSec 2
        return $response.StatusCode -ge 200 -and $response.StatusCode -lt 400
    }
    catch { return $false }
}

function Test-Port {
    param([int]$Port)
    $client = New-Object System.Net.Sockets.TcpClient
    try {
        $result = $client.BeginConnect('127.0.0.1', $Port, $null, $null)
        $ok = $result.AsyncWaitHandle.WaitOne(1000)
        if ($ok) { $client.EndConnect($result) }
        return $ok
    }
    catch { return $false }
    finally { $client.Close() }
}

function Get-DotEnvValue {
    param([string]$Key)
    if (-not (Test-Path -LiteralPath $envFile)) { return $null }
    foreach ($line in Get-Content -LiteralPath $envFile) {
        $trimmed = $line.Trim()
        if ($trimmed.Length -eq 0 -or $trimmed.StartsWith('#')) { continue }
        $equals = $trimmed.IndexOf('=')
        if ($equals -lt 0) { continue }
        $name = $trimmed.Substring(0, $equals).Trim()
        if ($name -eq $Key) { return $trimmed.Substring($equals + 1).Trim() }
    }
    return $null
}

function Wait-Until {
    param([scriptblock]$Condition, [int]$Seconds = 120, [string]$Failure)
    $deadline = (Get-Date).AddSeconds($Seconds)
    while ((Get-Date) -lt $deadline) {
        if (& $Condition) { return }
        Start-Sleep -Milliseconds 500
    }
    throw $Failure
}

function Ensure-MemGods {
    $python = $env:MEM_GODS_PYTHON
    if ([string]::IsNullOrWhiteSpace($python)) {
        $dotEnvPython = Get-DotEnvValue 'MEM_GODS_PYTHON'
        if (-not [string]::IsNullOrWhiteSpace($dotEnvPython)) { $python = $dotEnvPython }
        else { $python = 'python' }
    }

    $version = $null
    try {
        $versionOutput = & $python -c "import importlib.metadata; print(importlib.metadata.version('mem_gods'))" 2>$null
        if ($LASTEXITCODE -eq 0) { $version = ($versionOutput | Out-String).Trim() }
    }
    catch { $version = $null }

    if ($version -ne '1.0.2') {
        Write-Output 'Installing pinned Mem_Gods 1.0.2 for Python...'
        & $python -m pip install 'mem_gods==1.0.2'
        if ($LASTEXITCODE -ne 0) { throw 'Could not install pinned mem_gods==1.0.2.' }
    }
}

function Resolve-OpenCodeExecutable {
    $command = Get-Command opencode -ErrorAction SilentlyContinue
    if (-not $command) { throw 'OpenCode CLI is not installed or not on PATH.' }

    $source = $command.Source
    if ($source.EndsWith('.exe')) { return $source }

    if ($source.EndsWith('.ps1') -or $source.EndsWith('.cmd')) {
        $basedir = Split-Path -Parent $source
        $exe = Join-Path $basedir 'node_modules\@opencode\cli\bin\opencode.exe'
        if (Test-Path -LiteralPath $exe) { return $exe }
    }

    return $null
}

function Test-OpenCode {
    param([string]$BaseUrl, [string]$Token)
    $headers = @{}
    if (-not [string]::IsNullOrWhiteSpace($Token)) {
        $basicInput = if ($Token.Contains(':')) { $Token } else { "opencode:$Token" }
        $encoded = [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($basicInput))
        $headers['Authorization'] = "Basic $encoded"
    }
    try {
        $response = Invoke-WebRequest -UseBasicParsing -Uri "$BaseUrl/api/info" -Headers $headers -TimeoutSec 2
        return $response.StatusCode -ge 200 -and $response.StatusCode -lt 400
    }
    catch { return $false }
}

function Find-OpenCodeService {
    if (-not (Get-Command opencode -ErrorAction SilentlyContinue)) { return $null }

    $stateDir = $null
    try { $stateDir = (opencode debug paths state | Out-String).Trim() } catch { $stateDir = $null }
    if ([string]::IsNullOrWhiteSpace($stateDir)) {
        $userProfile = [Environment]::GetFolderPath('UserProfile')
        if ([string]::IsNullOrWhiteSpace($userProfile)) { $userProfile = $HOME }
        $stateDir = Join-Path $userProfile '.local\state\opencode'
    }

    $serviceFile = Join-Path $stateDir 'service.json'
    if (-not (Test-Path -LiteralPath $serviceFile)) { return $null }

    try { $service = Get-Content -Raw -LiteralPath $serviceFile | ConvertFrom-Json } catch { return $null }
    $url = [string]$service.url
    $password = [string]$service.password
    if ([string]::IsNullOrWhiteSpace($url) -or [string]::IsNullOrWhiteSpace($password)) { return $null }

    return [pscustomobject]@{ BaseUrl = $url.TrimEnd('/'); Token = $password }
}

function Start-OpenCodeIfLocal {
    $baseUrl = Get-DotEnvValue 'OPENCODE_BASE_URL'
    if ([string]::IsNullOrWhiteSpace($baseUrl)) { $baseUrl = $defaultOpenCodeBaseUrl }
    $baseUrl = $baseUrl.TrimEnd('/')

    $token = [Environment]::GetEnvironmentVariable('OPENCODE_AUTH_TOKEN', 'Process')
    if ([string]::IsNullOrWhiteSpace($token)) { $token = Get-DotEnvValue 'OPENCODE_AUTH_TOKEN' }
    if ([string]::IsNullOrWhiteSpace($token)) { $token = [Guid]::NewGuid().ToString('N') }
    $env:OPENCODE_AUTH_TOKEN = $token

    if (Test-OpenCode -BaseUrl $baseUrl -Token $token) { return }

    $existingOpenCode = Find-OpenCodeService
    if ($existingOpenCode -and (Test-OpenCode -BaseUrl $existingOpenCode.BaseUrl -Token $existingOpenCode.Token)) {
        $env:OPENCODE_BASE_URL = $existingOpenCode.BaseUrl
        $env:OPENCODE_AUTH_TOKEN = $existingOpenCode.Token
        return
    }

    $uri = [Uri]$baseUrl
    $isLocal = $uri.Scheme -eq 'http' -and (
        $uri.Host -eq '127.0.0.1' -or
        $uri.Host -eq 'localhost' -or
        $uri.Host -eq '::1'
    )

    if (-not $isLocal) { throw 'Remote OPENCODE_BASE_URL is not ready.' }

    $port = if ($uri.Port -gt 0) { $uri.Port } else { 80 }
    $openCodeExe = Resolve-OpenCodeExecutable
    $openCodeCommand = Get-Command opencode -ErrorAction SilentlyContinue
    if (-not $openCodeCommand) { throw 'OpenCode CLI is not installed or not on PATH.' }

    if (Test-Port -Port $port) { throw 'OpenCode port is in use but Basic auth did not verify.' }

    $serverArgs = @(
        'serve',
        '--hostname', '127.0.0.1',
        '--port', $port.ToString(),
        '--cors', $webUrl
    )

    if ($token.Contains(':')) {
        $credentialParts = $token.Split(':', 2)
        $env:OPENCODE_SERVER_USERNAME = $credentialParts[0]
        $env:OPENCODE_SERVER_PASSWORD = $credentialParts[1]
    }
    else {
        $env:OPENCODE_SERVER_USERNAME = 'opencode'
        $env:OPENCODE_SERVER_PASSWORD = $token
    }

    if ($openCodeExe) {
        Start-Process -FilePath $openCodeExe -ArgumentList $serverArgs -WorkingDirectory $repoRoot -WindowStyle Hidden
    }
    elseif ($openCodeCommand.Source.EndsWith('.ps1')) {
        $psArgs = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', $openCodeCommand.Source) + $serverArgs
        Start-Process -FilePath 'powershell' -ArgumentList $psArgs -WorkingDirectory $repoRoot -WindowStyle Hidden
    }
    else {
        Start-Process -FilePath $openCodeCommand.Source -ArgumentList $serverArgs -WorkingDirectory $repoRoot -WindowStyle Hidden
    }

    Wait-Until -Condition { Test-OpenCode -BaseUrl $baseUrl -Token $token } -Seconds 90 -Failure "OpenCode server did not become ready at $baseUrl."
}

function Start-IshtarApp {
    $apiUp = Test-Url $apiHealthUrl
    $webUp = Test-Url $webUrl

    if (-not $apiUp -and -not $webUp) {
        $devScript = Join-Path $PSScriptRoot 'dev.ps1'
        & $devScript -PreserveOpenCodeAuthToken -PreserveOpenCodeBaseUrl *> $null
    }
    elseif (-not $apiUp -or -not $webUp) {
        throw 'Only one of API/web is running; stop the partial instance before launching ISHTAR.'
    }

    Wait-Until -Condition { Test-Url $apiHealthUrl } -Seconds 300 -Failure 'ISHTAR API did not become ready.'
    Wait-Until -Condition { Test-Url $webUrl } -Seconds 120 -Failure 'ISHTAR web did not become ready.'
}

function Start-IshtarWorker {
    if (Get-Process ishtar-worker -ErrorAction SilentlyContinue) { return }

    $workerCommand = 'Set-Location "' + $repoRoot + '"; cargo run -p ishtar-worker'
    Start-Process -FilePath 'powershell' `
        -ArgumentList @('-NoProfile', '-Command', $workerCommand) `
        -WorkingDirectory $repoRoot -WindowStyle Hidden
}

function Find-StandaloneBrowser {
    $programFiles = [Environment]::GetFolderPath('ProgramFiles')
    $programFilesX86 = [Environment]::GetFolderPath('ProgramFilesX86')
    $localAppData = [Environment]::GetFolderPath('LocalApplicationData')

    $candidates = @(
        (Join-Path $programFilesX86 'Microsoft\Edge\Application\msedge.exe'),
        (Join-Path $programFiles 'Microsoft\Edge\Application\msedge.exe'),
        (Join-Path $localAppData 'Microsoft\Edge\Application\msedge.exe'),
        (Join-Path $programFiles 'Google\Chrome\Application\chrome.exe'),
        (Join-Path $programFilesX86 'Google\Chrome\Application\chrome.exe'),
        (Join-Path $localAppData 'Google\Chrome\Application\chrome.exe')
    )

    foreach ($candidate in $candidates) {
        if ($candidate -and (Test-Path -LiteralPath $candidate)) { return $candidate }
    }
    return $null
}

function Open-Ishtar {
    param([bool]$Standalone)

    $token = Get-DotEnvValue 'ISHTAR_AUTH_TOKEN'
    if ([string]::IsNullOrWhiteSpace($token)) {
        $initScript = Join-Path $PSScriptRoot 'init-dev.ps1'
        & $initScript *> $null
        $token = Get-DotEnvValue 'ISHTAR_AUTH_TOKEN'
    }

    $url = "$webUrl/?token=$([Uri]::EscapeDataString($token))"
    if (-not $Standalone) {
        Start-Process $url
        Write-Output "ISHTAR web ready: $url"
        return
    }

    $browser = Find-StandaloneBrowser
    if ($browser) {
        $appProfile = Join-Path ([IO.Path]::GetTempPath()) 'ishtar-app-browser'
        New-Item -ItemType Directory -Force -Path $appProfile | Out-Null
        $arguments = @("--app=$url", "--user-data-dir=$appProfile")
        Start-Process -FilePath $browser -ArgumentList $arguments
        Write-Output "ISHTAR app window ready: $url"
    }
    else {
        Start-Process $url
        Write-Output "No standalone Edge/Chrome found; opened normal browser: $url"
    }
}

Set-Location $repoRoot

$apiAlreadyUp = Test-Url $apiHealthUrl
$webAlreadyUp = Test-Url $webUrl
if ($apiAlreadyUp -and $webAlreadyUp) {
    Start-IshtarWorker
    Open-Ishtar -Standalone $desktopMode
    return
}

if (-not (Test-Path -LiteralPath $envFile)) {
    $initScript = Join-Path $PSScriptRoot 'init-dev.ps1'
    & $initScript *> $null
}

if (-not (Test-Path -LiteralPath (Join-Path $repoRoot 'node_modules'))) {
    & pnpm install
    if ($LASTEXITCODE -ne 0) { throw 'pnpm install failed.' }
}

Ensure-MemGods
Start-OpenCodeIfLocal

# If app services are already running, avoid reading a token-less environment
# from a partially initialized launcher. Ensure local secrets before reading it.
$authToken = Get-DotEnvValue 'ISHTAR_AUTH_TOKEN'
$masterKey = Get-DotEnvValue 'ISHTAR_MASTER_KEY'
if ([string]::IsNullOrWhiteSpace($authToken) -or [string]::IsNullOrWhiteSpace($masterKey)) {
    $initScript = Join-Path $PSScriptRoot 'init-dev.ps1'
    & $initScript *> $null
}

Start-IshtarApp
Start-IshtarWorker
Open-Ishtar -Standalone $desktopMode
