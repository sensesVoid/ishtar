$ErrorActionPreference = 'Continue'

$repoRoot = Split-Path -Parent $PSScriptRoot
$command = Join-Path $PSScriptRoot 'ishtar.cmd'

function Assert-True {
    param([bool]$Condition, [string]$Message)
    if (-not $Condition) { throw $Message }
}

function Invoke-Ishtar {
    param([string[]]$Arguments)
    $output = & $command @Arguments 2>&1
    $code = $LASTEXITCODE
    if ($null -eq $code) { $code = 0 }
    return [pscustomobject]@{
        Code = $code
        Text = ($output | Out-String)
    }
}

function Assert-HelpAccepted {
    param([string]$Name, [string[]]$Arguments)
    $result = Invoke-Ishtar -Arguments ($Arguments + '--help')
    Assert-True ($result.Code -eq 0) "$Name exited $($result.Code): $($result.Text)"
    Assert-True ($result.Text -match 'ishtar --web') "$Name missing `ishtar --web` in help"
    Assert-True ($result.Text -match 'ishtar --desktop') "$Name missing `ishtar --desktop` in help"
    Assert-True ($result.Text -match 'ishtar --dekstop') "$Name missing `ishtar --dekstop` in help"
}

Assert-HelpAccepted 'bare' @()
Assert-HelpAccepted '--web' @('--web')
Assert-HelpAccepted '--desktop' @('--desktop')
Assert-HelpAccepted '--dekstop' @('--dekstop')

$conflict = Invoke-Ishtar -Arguments @('--web', '--desktop')
Assert-True ($conflict.Code -ne 0) '`ishtar --web --desktop` unexpectedly succeeded'
Assert-True ($conflict.Text -match 'not be used together') "conflict message missing: $($conflict.Text)"

$unknown = Invoke-Ishtar -Arguments @('--bogus')
Assert-True ($unknown.Code -ne 0) '`ishtar --bogus` unexpectedly succeeded'
Assert-True ($unknown.Text -match 'Unknown option') "unknown-option message missing: $($unknown.Text)"

$secretArgument = Invoke-Ishtar -Arguments @('--api-key=SENTINEL-NOT-FOR-OUTPUT')
Assert-True ($secretArgument.Code -ne 0) '`ishtar --api-key=...` unexpectedly succeeded'
Assert-True ($secretArgument.Text -match 'Unknown option') "unknown-option message missing for secret-shaped arg"
Assert-True ($secretArgument.Text -notmatch 'SENTINEL-NOT-FOR-OUTPUT') "unknown argument leaked secret-shaped content"

Write-Output 'ishtar launcher tests passed'
