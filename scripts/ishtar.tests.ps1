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

# An API process that exits during migration/startup must not consume the full readiness timeout.
$ishtarScript = Join-Path $PSScriptRoot 'ishtar.ps1'
$ishtarAst = [System.Management.Automation.Language.Parser]::ParseFile($ishtarScript, [ref]$null, [ref]$null)
$waitUntil = $ishtarAst.Find({
    param($node)
    $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Wait-Until'
}, $true)
Assert-True ($null -ne $waitUntil) 'Wait-Until helper is missing'
if ($null -ne $waitUntil) {
    . ([System.Management.Automation.ScriptBlock]::Create($waitUntil.Extent.Text))
    Assert-True ((Get-Command Wait-Until).Parameters.ContainsKey('StopIf')) 'Wait-Until has no StopIf parameter'
    $stopWasChecked = $false
    $stopwatch = [Diagnostics.Stopwatch]::StartNew()
    try {
        Wait-Until -Condition { $false } -Seconds 30 -Failure 'API process exited.' -StopIf { $true }
        throw 'Wait-Until unexpectedly succeeded'
    }
    catch {
        $stopWasChecked = $_.Exception.Message -eq 'API process exited.'
    }
    $stopwatch.Stop()
    Assert-True ($stopWasChecked -and $stopwatch.Elapsed.TotalSeconds -lt 2) `
        'Wait-Until did not stop when StopIf returned true'
}

$devScript = Join-Path $PSScriptRoot 'dev.ps1'
$ast = [System.Management.Automation.Language.Parser]::ParseFile($devScript, [ref]$null, [ref]$null)

# Regression: Windows PowerShell 5.1 turns native stderr into NativeCommandError
# when ErrorActionPreference=Stop, even when the native process exits 0.
$invokeNative = $ast.Find({
    param($node)
    $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and
        $node.Name -eq 'Invoke-Native'
}, $true)
Assert-True ($null -ne $invokeNative) 'Invoke-Native helper is missing'

if ($null -ne $invokeNative) {
    . ([System.Management.Automation.ScriptBlock]::Create($invokeNative.Extent.Text))

    $scratchDir = Join-Path ([IO.Path]::GetTempPath()) ("ishtar-native-test-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Force -Path $scratchDir | Out-Null
    $nativeScript = Join-Path $scratchDir 'progress-on-stderr.cmd'
    try {
        [IO.File]::WriteAllText($nativeScript, "@echo progress 1>&2`r`n@exit /b 0`r`n")
        $ErrorActionPreference = 'Stop'
        Invoke-Native -FilePath $nativeScript -Failure 'Native progress failed.'
        Assert-True $true 'native stderr with exit code zero failed'
    }
    finally {
        if (Test-Path -LiteralPath $scratchDir) { Remove-Item -LiteralPath $scratchDir -Recurse -Force }
    }
}

$findDockerDesktop = $ast.Find({
    param($node)
    $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and
        $node.Name -eq 'Find-DockerDesktop'
}, $true)
Assert-True ($null -ne $findDockerDesktop) 'Find-DockerDesktop helper is missing'

if ($null -ne $findDockerDesktop) {
    . ([System.Management.Automation.ScriptBlock]::Create($findDockerDesktop.Extent.Text))
    $scratchDir = Join-Path ([IO.Path]::GetTempPath()) ("ishtar-docker-test-" + [Guid]::NewGuid().ToString('N'))
    $dockerDesktop = Join-Path $scratchDir 'Docker Desktop.exe'
    try {
        New-Item -ItemType Directory -Force -Path $scratchDir | Out-Null
        [IO.File]::WriteAllText($dockerDesktop, '')
        Assert-True ((Find-DockerDesktop -Candidates @($dockerDesktop)) -eq $dockerDesktop) `
            'installed Docker Desktop was not found'
    }
    finally {
        if (Test-Path -LiteralPath $scratchDir) { Remove-Item -LiteralPath $scratchDir -Recurse -Force }
    }
}

# Regression: service children must not open extra terminal windows.
$startHiddenProcess = $ast.Find({
    param($node)
    $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and
        $node.Name -eq 'Start-HiddenProcess'
}, $true)
Assert-True ($null -ne $startHiddenProcess) 'Start-HiddenProcess helper is missing'

if ($null -ne $startHiddenProcess) {
    . ([System.Management.Automation.ScriptBlock]::Create($startHiddenProcess.Extent.Text))
    $sleepExe = Join-Path ([Environment]::GetFolderPath('Windows')) 'System32\WindowsPowerShell\v1.0\powershell.exe'
    $process = Start-HiddenProcess `
        -FilePath $sleepExe `
        -Arguments @('-NoProfile', '-Command', 'Start-Sleep -Seconds 5') `
        -WorkingDirectory $repoRoot
    try {
        $process.Kill()
        $process.WaitForExit()
    }
    finally { $process.Dispose() }

    $cmdExe = Join-Path ([Environment]::GetFolderPath('Windows')) 'System32\cmd.exe'
    $process = Start-HiddenProcess -FilePath $cmdExe -WorkingDirectory $repoRoot
    try {
        Assert-True ($process.StartInfo.WindowStyle -eq [Diagnostics.ProcessWindowStyle]::Hidden) `
            'service process did not request a hidden window'
        Assert-True ($process.StartInfo.Arguments -notmatch '(^|\s)-NoExit(\s|$)') `
            'service process requested -NoExit'
    }
    finally {
        if (-not $process.HasExited) { $process.Kill() }
        $process.Dispose()
    }
}

Write-Output 'ishtar launcher tests passed'
