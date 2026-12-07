<#
.SYNOPSIS
    Run the ISHTAR Phase 2 gate demo end-to-end (GUI-06).

.DESCRIPTION
    Starts the deterministic fake OpenCode gateway (apps/web/e2e/fake-opencode.mjs)
    and a private API instance, then asserts the Phase 2 exit criteria at the
    API level:
      1. contracts/openui/* pinned hash matches library.json + version.json.
      2. output:"openui" sends the composed registry prompt upstream
         (fake /debug/last-prompt carries <ishtar_rules> + the request).
      3. The streamed dashboard validates and persists as an `openui` part
         with parse_status ok + the pinned registry hash.
      4. FilterTable / RefreshData / ExportTable work through the validated
         action gateway; unknown action -> 422, stale hash -> 409.
      5. A malformed generation is never persisted as valid: parse_status
         error + invalid_openui_response error part, message failed.
      6. PATCH parse-status reports persist on the part and round-trip.
      7. Transcript replay (GET messages) makes no new model call
         (fake /debug/prompt-count unchanged).

    The script owns both processes (fake gateway + API) on ports that do not
    collide with dev.ps1 (API 3102, fake 4106 by default). It exits non-zero
    if any check fails. The browser-level half of the gate (progressive
    streaming render, reload replay in the UI) is exercised by
    apps/web/e2e/generative-ui.spec.ts (`pnpm --filter web e2e`).

.EXAMPLE
    ./scripts/gate-phase-2.ps1
#>

[CmdletBinding()]
param(
    [int]$ApiPort = 3102,
    [int]$FakePort = 4106,
    [int]$HealthTimeoutSec = 120,
    [string]$DatabaseUrl = 'postgres://ishtar:ishtar@localhost:5432/ishtar',
    [string]$Token = 'gate-phase-2-token'
)

$ErrorActionPreference = 'Stop'

try { Add-Type -AssemblyName System.Net.Http -ErrorAction Stop } catch { }

$repoRoot = Split-Path -Parent $PSScriptRoot
$serverExe = Join-Path $repoRoot 'target/debug/ishtar-server.exe'
$fakeScript = Join-Path $repoRoot 'apps/web/e2e/fake-opencode.mjs'
$baseUrl = "http://127.0.0.1:$ApiPort"
$fakeUrl = "http://127.0.0.1:$FakePort"
$script:PinnedHash = 'sha256:b2384298b7710a88faa22b5dafc480dad2c1079419697b0ef0e080cd5a9b44b8'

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
    catch { return $false }
    finally { $client.Close() }
}

function Invoke-Api {
    param(
        [string]$Method = 'GET',
        [string]$Path,
        [string]$Body,
        [int]$TimeoutSec = 15,
        [string]$Base = $baseUrl,
        [bool]$UseToken = $true
    )
    $client = New-Object System.Net.Http.HttpClient
    $client.Timeout = [TimeSpan]::FromSeconds($TimeoutSec)
    try {
        $url = "$Base$Path"
        $req = New-Object System.Net.Http.HttpRequestMessage ([System.Net.Http.HttpMethod]::new($Method)), $url
        if ($UseToken) {
            $req.Headers.Authorization = New-Object System.Net.Http.Headers.AuthenticationHeaderValue('Bearer', $Token)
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

function Start-Proc {
    param([string]$FilePath, [string]$Arguments, [string]$WorkingDir)
    $out = Join-Path $env:TEMP ("ishtar-gate2-out-{0}.log" -f ([guid]::NewGuid().ToString('N')))
    $err = Join-Path $env:TEMP ("ishtar-gate2-err-{0}.log" -f ([guid]::NewGuid().ToString('N')))
    $startArgs = @{
        FilePath              = $FilePath
        WorkingDirectory      = $WorkingDir
        PassThru              = $true
        RedirectStandardOutput = $out
        RedirectStandardError  = $err
    }
    if ($Arguments) { $startArgs.ArgumentList = $Arguments }
    $proc = Start-Process @startArgs
    return [pscustomobject]@{ Proc = $proc; Out = $out; Err = $err }
}

function Stop-Proc {
    param($Handle)
    if ($Handle -and $Handle.Proc -and -not $Handle.Proc.HasExited) {
        Stop-Process -Id $Handle.Proc.Id -Force -ErrorAction SilentlyContinue
        try { $Handle.Proc.WaitForExit(5000) | Out-Null } catch { }
    }
}

function Wait-Health {
    param([int]$TimeoutSec)
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    while ((Get-Date) -lt $deadline) {
        try {
            $r = Invoke-Api -Path '/api/v1/health' -UseToken $false -TimeoutSec 3
            if ($r.Status -eq 200) { return $true }
        }
        catch { }
        if (Test-Port -Port $FakePort -TimeoutMs 200) {
            try {
                $f = Invoke-Api -Path '/health' -Base $fakeUrl -UseToken $false -TimeoutSec 2
                if ($f.Status -eq 200) { return $true }
            }
            catch { }
        }
        Start-Sleep -Milliseconds 500
    }
    return $false
}

function Get-Assistants {
    param([string]$SessionId)
    $resp = Invoke-Api -Path "/api/v1/sessions/$SessionId/messages"
    if ($resp.Status -ne 200) { return @() }
    return @($resp.Json.items | Where-Object { $_.role -eq 'assistant' })
}

function Wait-Assistant {
    param(
        [string]$SessionId,
        [string]$Status,
        [int]$TimeoutSec = 45
    )
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    while ((Get-Date) -lt $deadline) {
        $assistants = Get-Assistants -SessionId $SessionId
        $last = $assistants | Select-Object -Last 1
        if ($last -and $last.status -eq $Status) { return $last }
        Start-Sleep -Milliseconds 400
    }
    return $null
}

function Get-OpenUiPart {
    param($Assistant)
    if (-not $Assistant) { return $null }
    return $Assistant.parts | Where-Object { $_.part_type -eq 'openui' } | Select-Object -First 1
}

# --- Preconditions ------------------------------------------------------------

if (Test-Port -Port $ApiPort) { throw "Port $ApiPort is already in use. Stop the dev API before running the gate." }
if (Test-Port -Port $FakePort) { throw "Port $FakePort is already in use. Stop the process holding it before running the gate." }

Write-Host 'Building ishtar-server...' -ForegroundColor Cyan
cargo build -p ishtar-server
if ($LASTEXITCODE -ne 0) { throw "cargo build -p ishtar-server failed with exit code $LASTEXITCODE" }
if (-not (Test-Path $serverExe)) { throw "server binary not found at $serverExe" }

# --- Run ----------------------------------------------------------------------

$apiHandle = $null
$fakeHandle = $null
try {
    # 1. Registry pin.
    $version = Get-Content (Join-Path $repoRoot 'contracts/openui/version.json') -Raw | ConvertFrom-Json
    $library = Get-Content (Join-Path $repoRoot 'contracts/openui/library.json') -Raw | ConvertFrom-Json
    Assert-True ($version.hash -eq $script:PinnedHash) 'version.json pins registry 1.1.0 hash' "hash=$($version.hash)"
    Assert-True ($library.registry_hash -eq $script:PinnedHash) 'library.json registry_hash matches version.json'

    $env:FAKE_OPENCODE_PORT = "$FakePort"
    $fakeHandle = Start-Proc -FilePath 'node' -Arguments "`"$fakeScript`"" -WorkingDir $repoRoot

    $env:DATABASE_URL = $DatabaseUrl
    $env:ISHTAR_AUTH_TOKEN = $Token
    $env:ISHTAR_ENV = 'dev'
    $env:ISHTAR_BIND_ADDR = "127.0.0.1:$ApiPort"
    $env:OPENCODE_BASE_URL = $fakeUrl
    $apiHandle = Start-Proc -FilePath $serverExe -Arguments '' -WorkingDir $repoRoot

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
        $apiErr = if (Test-Path $apiHandle.Err) { Get-Content $apiHandle.Err -Raw } else { '' }
        throw "API did not become healthy within $HealthTimeoutSec s. stderr=[$apiErr]"
    }
    Assert-True $true 'API + fake gateway start'

    # Project + session (demo steps 1-2).
    $projectBody = (@{ name = "Gate Project $(Get-Date -Format 'yyyyMMddHHmmss')" } | ConvertTo-Json -Compress)
    $project = Invoke-Api -Method 'POST' -Path '/api/v1/projects' -Body $projectBody
    Assert-True ($project.Status -eq 201) 'Create project returns 201' "status=$($project.Status)"
    $projectId = $project.Json.id

    $sessionBody = (@{
        title        = 'Gate generative session'
        project_id   = $projectId
        model        = @{ provider_id = 'fake'; model_id = 'fast' }
    } | ConvertTo-Json -Compress)
    $session = Invoke-Api -Method 'POST' -Path '/api/v1/sessions' -Body $sessionBody
    Assert-True ($session.Status -eq 201) 'Create session returns 201' "status=$($session.Status) body=$($session.Body)"
    $sessionId = $session.Json.id

    # Dashboard request in openui mode (demo steps 3-4).
    $promptBody = (@{
        text       = 'Build a dashboard comparing my artifacts by type and size.'
        output     = 'openui'
        model      = @{ provider_id = 'fake'; model_id = 'fast' }
    } | ConvertTo-Json -Compress)
    $prompted = Invoke-Api -Method 'POST' -Path "/api/v1/sessions/$sessionId/messages" -Body $promptBody
    Assert-True ($prompted.Status -eq 202) 'openui prompt accepted (202)' "status=$($prompted.Status)"
    Assert-True ($prompted.Json.output_mode -eq 'openui') 'Receipt carries output_mode=openui'
    Assert-True ($prompted.Json.registry_hash -eq $script:PinnedHash) 'Receipt carries pinned registry_hash'

    Start-Sleep -Milliseconds 800
    $lastPrompt = Invoke-Api -Path '/debug/last-prompt' -Base $fakeUrl -UseToken $false
    $lastText = $lastPrompt.Json.text
    Assert-True ($lastText -like '*<ishtar_rules>*') 'Server sent the composed registry prompt (<ishtar_rules>)'
    Assert-True ($lastText -like '*Build a dashboard comparing*') 'Composed prompt carries the user request'

    $assistant = Wait-Assistant -SessionId $sessionId -Status 'completed'
    Assert-True ($null -ne $assistant) 'Dashboard assistant completes' "assistants=$(@(Get-Assistants -SessionId $sessionId).Count)"
    $part = Get-OpenUiPart -Assistant $assistant
    Assert-True ($null -ne $part) 'Assistant carries an openui part'
    Assert-True ($part.metadata.parse_status -eq 'ok') 'openui part parse_status=ok' "metadata=$($part.metadata | ConvertTo-Json -Compress)"
    Assert-True ($part.metadata.registry_hash -eq $script:PinnedHash) 'openui part stamped with pinned registry_hash'
    Assert-True ($part.content.text -like '*DataTable*') 'Stored source is the generated dashboard'
    $assistantId = $assistant.id
    $partId = $part.id

    # Actions (demo step 5).
    $filterBody = (@{
        message_id    = $assistantId
        registry_hash = $script:PinnedHash
        action        = 'FilterTable'
        args          = @{ tableId = 'artifacts'; column = 'region'; value = 'EMEA' }
    } | ConvertTo-Json -Compress)
    $filter = Invoke-Api -Method 'POST' -Path '/api/v1/generative/actions' -Body $filterBody
    Assert-True ($filter.Status -eq 200 -and $filter.Json.result.count -eq 1) 'FilterTable filters the persisted table (EMEA -> 1 row)' "status=$($filter.Status) body=$($filter.Body)"

    $refreshBody = (@{
        message_id    = $assistantId
        registry_hash = $script:PinnedHash
        action        = 'RefreshData'
        args          = @{ queryId = 'projects.summary' }
    } | ConvertTo-Json -Compress)
    $refresh = Invoke-Api -Method 'POST' -Path '/api/v1/generative/actions' -Body $refreshBody
    Assert-True ($refresh.Status -eq 200) 'RefreshData runs the allowlisted query' "status=$($refresh.Status)"

    $exportBody = (@{
        message_id    = $assistantId
        registry_hash = $script:PinnedHash
        action        = 'ExportTable'
        args          = @{ tableId = 'artifacts'; filename = 'gate-artifacts.csv' }
    } | ConvertTo-Json -Compress)
    $export = Invoke-Api -Method 'POST' -Path '/api/v1/generative/actions' -Body $exportBody
    $artifactId = $export.Json.result.artifact_id
    Assert-True ($export.Status -eq 200 -and -not [string]::IsNullOrWhiteSpace($artifactId)) 'ExportTable creates a CSV artifact (demo step 6)' "status=$($export.Status) body=$($export.Body)"
    if ($artifactId) {
        $download = Invoke-Api -Path "/api/v1/artifacts/$artifactId/download"
        Assert-True ($download.Status -eq 200 -and $download.Body -like '*plan.md*') 'Exported artifact downloads as CSV with plan.md'
    }

    # Rejections (demo step 8 + security row).
    $badAction = Invoke-Api -Method 'POST' -Path '/api/v1/generative/actions' -Body (@{
        message_id = $assistantId; registry_hash = $script:PinnedHash; action = 'DropEverything'; args = @{}
    } | ConvertTo-Json -Compress)
    Assert-True ($badAction.Status -eq 422 -and $badAction.Json.error.code -eq 'unknown_action') 'Unknown action rejected (422 unknown_action)' "status=$($badAction.Status)"

    $staleBody = (@{
        message_id    = $assistantId
        registry_hash = 'sha256:0000000000000000000000000000000000000000000000000000000000000000'
        action        = 'FilterTable'
        args          = @{ tableId = 'artifacts'; column = 'region'; value = 'EMEA' }
    } | ConvertTo-Json -Compress)
    $stale = Invoke-Api -Method 'POST' -Path '/api/v1/generative/actions' -Body $staleBody
    Assert-True ($stale.Status -eq 409 -and $stale.Json.error.code -eq 'registry_version_mismatch') 'Stale registry hash rejected (409)' "status=$($stale.Status)"

    # Parse-status report round-trip.
    $patchBody = (@{ parse_status = 'error'; error = 'gate renderer report' } | ConvertTo-Json -Compress)
    $patched = Invoke-Api -Method 'PATCH' -Path "/api/v1/messages/$assistantId/parts/$partId" -Body $patchBody
    Assert-True ($patched.Status -eq 200 -and $patched.Json.metadata.parse_status -eq 'error') 'PATCH parse_status=error persists' "status=$($patched.Status)"
    $assistantsNow = Get-Assistants -SessionId $sessionId
    $reloadedPart = Get-OpenUiPart -Assistant ($assistantsNow | Where-Object { $_.id -eq $assistantId })
    Assert-True ($reloadedPart.metadata.parse_status -eq 'error' -and $reloadedPart.metadata.error -eq 'gate renderer report') 'Reloaded transcript carries the reported parse error'
    $patchOk = Invoke-Api -Method 'PATCH' -Path "/api/v1/messages/$assistantId/parts/$partId" -Body '{"parse_status":"ok"}'
    Assert-True ($patchOk.Status -eq 200 -and $patchOk.Json.metadata.parse_status -eq 'ok') 'PATCH parse_status=ok clears the error'

    # Malformed generation: rejected at validation, never valid.
    $badPrompt = Invoke-Api -Method 'POST' -Path "/api/v1/sessions/$sessionId/messages" -Body (@{
        text = 'malformed-openui-trigger please'; output = 'openui'
        model = @{ provider_id = 'fake'; model_id = 'fast' }
    } | ConvertTo-Json -Compress)
    Assert-True ($badPrompt.Status -eq 202) 'Malformed-prompt turn accepted (generation itself runs)'
    $badAssistant = Wait-Assistant -SessionId $sessionId -Status 'failed'
    Assert-True ($null -ne $badAssistant) 'Malformed generation fails the assistant message'
    $badPart = Get-OpenUiPart -Assistant $badAssistant
    Assert-True ($badPart.metadata.parse_status -eq 'error') 'Malformed part stored with parse_status=error (not valid)' "metadata=$($badPart.metadata | ConvertTo-Json -Compress)"
    $errorPart = $badAssistant.parts | Where-Object { $_.part_type -eq 'error' } | Select-Object -First 1
    Assert-True ($errorPart.content.code -eq 'invalid_openui_response') 'Structured invalid_openui_response error part recorded' "error=$($errorPart.content | ConvertTo-Json -Compress)"

    # Replay makes no model call (demo step 7, API half).
    $before = (Invoke-Api -Path '/debug/prompt-count' -Base $fakeUrl -UseToken $false).Json.total
    $null = Invoke-Api -Path "/api/v1/sessions/$sessionId/messages"
    $null = Invoke-Api -Path "/api/v1/sessions/$sessionId/messages/$assistantId"
    Start-Sleep -Milliseconds 600
    $after = (Invoke-Api -Path '/debug/prompt-count' -Base $fakeUrl -UseToken $false).Json.total
    Assert-True ($before -eq $after) "Transcript replay makes no model call (prompts=$before -> $after)"
}
finally {
    Stop-Proc -Handle $apiHandle
    Stop-Proc -Handle $fakeHandle
}

Write-Host ''
if ($script:Failures -eq 0) {
    Write-Host "PHASE 2 GATE PASSED ($script:Checks checks)" -ForegroundColor Green
    exit 0
}
else {
    Write-Host "PHASE 2 GATE FAILED ($script:Failures of $script:Checks checks failed)" -ForegroundColor Red
    exit 1
}
