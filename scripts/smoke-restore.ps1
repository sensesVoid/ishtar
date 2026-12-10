<#
.SYNOPSIS
    EXT-07 post-restore smoke: health, ready, audit chain, projects,
    event replay, memory recall, scheduled task, artifact download.

.DESCRIPTION
    Runs against an already-running API (restore.ps1 starts one for its
    internal smoke; the drill also runs this standalone). Expected IDs
    are optional: when given they are asserted; when omitted the
    generic checks (health/ready/audit/projects/events) still run.
    The token is never printed. Throws on the first failed check
    (non-zero exit when run via -File); never calls `exit`.
#>
[CmdletBinding()]
param(
    [string]$BaseUrl = 'http://127.0.0.1:3117',
    [string]$Token = $env:ISHTAR_AUTH_TOKEN,
    [string]$ExpectedProjectId = '',
    [string]$ExpectedArtifactId = '',
    [string]$ExpectedArtifactText = '',
    [string]$ExpectedScheduleId = '',
    [string]$MemoryScope = '',
    [string]$MemoryQuery = '',
    [string]$ExpectedMemoryId = '',
    [switch]$RunSchedule,
    [int]$TimeoutSec = 30
)

$ErrorActionPreference = 'Stop'
if ([string]::IsNullOrWhiteSpace($Token)) { throw 'Token is required (pass -Token or set ISHTAR_AUTH_TOKEN); value never printed' }

try { Add-Type -AssemblyName System.Net.Http -ErrorAction Stop } catch { }
$BaseUrl = $BaseUrl.TrimEnd('/')

function Assert-True {
    param([bool]$Condition, [string]$Name, [string]$Detail = '')
    if (-not $Condition) {
        $suffix = if ($Detail) { "  ($Detail)" } else { '' }
        throw "SMOKE FAILED: $Name$suffix"
    }
    Write-Host "  ok: $Name"
}

function Invoke-Api {
    param(
        [string]$Method = 'GET',
        [string]$Path,
        [string]$Body,
        [bool]$UseToken = $true
    )
    $client = New-Object System.Net.Http.HttpClient
    $client.Timeout = [TimeSpan]::FromSeconds($TimeoutSec)
    try {
        $req = New-Object System.Net.Http.HttpRequestMessage ([System.Net.Http.HttpMethod]::new($Method)), "$BaseUrl$Path"
        if ($UseToken) {
            $req.Headers.Authorization = New-Object System.Net.Http.Headers.AuthenticationHeaderValue('Bearer', $Token)
        }
        if (-not [string]::IsNullOrEmpty($Body)) {
            $req.Content = New-Object System.Net.Http.StringContent($Body, [System.Text.Encoding]::UTF8, 'application/json')
        }
        $resp = $client.SendAsync($req).GetAwaiter().GetResult()
        $text = $resp.Content.ReadAsStringAsync().GetAwaiter().GetResult()
        $json = $null
        if ($text) { try { $json = $text | ConvertFrom-Json } catch { $json = $null } }
        return [pscustomobject]@{ Status = [int]$resp.StatusCode; Body = $text; Json = $json }
    } finally { $client.Dispose() }
}

# --- health / ready -------------------------------------------------------
$health = Invoke-Api -Path '/api/v1/health' -UseToken $false
Assert-True ($health.Status -eq 200) 'GET /api/v1/health 200' "status=$($health.Status)"

$ready = Invoke-Api -Path '/api/v1/ready' -UseToken $false
Assert-True ($ready.Status -eq 200) 'GET /api/v1/ready 200' "status=$($ready.Status) body=$($ready.Body)"
if ($MemoryScope) {
    Assert-True ($ready.Json.memory -eq 'healthy') 'ready reports memory healthy (sidecar wired)' "body=$($ready.Body)"
}

# --- audit chain ----------------------------------------------------------
$audit = Invoke-Api -Path '/api/v1/audit/verify'
Assert-True ($audit.Status -eq 200 -and $audit.Json.ok -eq $true) 'GET /api/v1/audit/verify ok' "status=$($audit.Status) body=$($audit.Body)"

# --- projects -------------------------------------------------------------
$projects = Invoke-Api -Path '/api/v1/projects'
Assert-True ($projects.Status -eq 200) 'GET /api/v1/projects 200' "status=$($projects.Status)"
if ($ExpectedProjectId) {
    $ids = @($projects.Json.items | ForEach-Object { [string]$_.id })
    Assert-True ($ids -contains $ExpectedProjectId) 'expected project survives restore' "ids=$($ids -join ',')"
}

# --- event replay (SSE, bounded curl read; curl exit 28 on --max-time is
# expected for a never-ending stream, the received frames are the assert) --
if (-not (Get-Command curl.exe -ErrorAction SilentlyContinue)) {
    throw 'curl.exe is required for the SSE replay check'
}
$eventText = (& curl.exe -s -N --max-time 3 -H "Authorization: Bearer $Token" "$BaseUrl/api/v1/events?after=0" 2>$null | Out-String)
Assert-True ($eventText -match 'data:') 'event replay delivered SSE frames' "bytes=$([System.Text.Encoding]::UTF8.GetByteCount($eventText))"
if ($ExpectedProjectId) {
    Assert-True ($eventText -match 'project\.created') 'event replay includes project.created for restored project'
}

# --- memory recall --------------------------------------------------------
if ($MemoryScope) {
    $searchBody = @{ scope = $MemoryScope; query = $MemoryQuery; limit = 10 } | ConvertTo-Json -Compress
    $search = Invoke-Api -Method 'POST' -Path '/api/v1/memories/search' -Body $searchBody
    Assert-True ($search.Status -eq 200) 'POST /api/v1/memories/search 200' "status=$($search.Status) body=$($search.Body)"
    $memIds = @($search.Json.items | ForEach-Object { [string]$_.id })
    if ($ExpectedMemoryId) {
        Assert-True ($memIds -contains $ExpectedMemoryId) 'expected memory fact recalled after restore' "ids=$($memIds -join ',')"
    } else {
        Assert-True ($memIds.Count -ge 1) 'memory recall returns at least one fact' "ids=$($memIds -join ',')"
    }
}

# --- scheduled task -------------------------------------------------------
if ($ExpectedScheduleId) {
    $sched = Invoke-Api -Path "/api/v1/schedules/$ExpectedScheduleId"
    Assert-True ($sched.Status -eq 200) 'GET schedule by id 200 after restore' "status=$($sched.Status) body=$($sched.Body)"
    Assert-True ($sched.Json.enabled -eq $true) 'restored schedule is enabled'
    if ($RunSchedule) {
        $run = Invoke-Api -Method 'POST' -Path "/api/v1/schedules/$ExpectedScheduleId/run" -Body '{}'
        Assert-True ($run.Status -eq 202 -and -not [string]::IsNullOrWhiteSpace([string]$run.Json.task_id)) `
            'schedule run-now fires (202 + task_id)' "status=$($run.Status) body=$($run.Body)"
    }
}

# --- artifact download -----------------------------------------------------
if ($ExpectedArtifactId) {
    $dl = Invoke-Api -Path "/api/v1/artifacts/$ExpectedArtifactId/download"
    Assert-True ($dl.Status -eq 200) 'artifact download 200 after restore' "status=$($dl.Status)"
    if ($ExpectedArtifactText -ne '') {
        Assert-True ($dl.Body -eq $ExpectedArtifactText) 'artifact bytes match pre-backup content' "body=$($dl.Body)"
    }
}

Write-Host 'RESTORE SMOKE PASSED'
