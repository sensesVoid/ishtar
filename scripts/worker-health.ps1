# AUT-02: minimal local worker health check.
#
# Queries GET /api/v1/ready on a loopback API (the route is exempt
# from bearer auth) and reports the worker field. No secrets are
# required or printed, and non-loopback targets are refused.
# Exit 0 only when the response reports worker = "ok".
param(
    [string]$BaseUrl = "http://127.0.0.1:3001"
)

$uri = [Uri]$BaseUrl
if ($uri.Host -notin @("127.0.0.1", "localhost", "::1")) {
    Write-Error "worker-health.ps1 only targets loopback APIs (got host '$($uri.Host)')"
    exit 2
}

$readyUrl = "$BaseUrl/api/v1/ready"
try {
    $response = Invoke-WebRequest -Uri $readyUrl -Method Get -TimeoutSec 5 -UseBasicParsing
    $body = $response.Content | ConvertFrom-Json
} catch {
    Write-Warning "GET $readyUrl failed: $($_.Exception.Message)"
    exit 1
}

Write-Output "ready status: $($body.status)"
Write-Output "worker: $($body.worker)"

if ($body.worker -eq "ok") {
    exit 0
}
Write-Warning "worker is not reporting ok (worker=$($body.worker))"
exit 1
