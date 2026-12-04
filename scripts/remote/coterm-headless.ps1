[CmdletBinding()]
param(
    [Parameter(Mandatory = $true, Position = 0)]
    [ValidateSet('start', 'stop', 'status', 'pair', 'devices', 'logs', 'install-autostart', 'uninstall-autostart', 'build')]
    [string]$Command,

    [ValidateRange(18000, 18999)]
    [int]$Port = 18420,

    [string]$ReverseSsh = $null,
    [ValidateRange(18000, 18999)]
    [Nullable[int]]$ReversePort = $null,

    [string]$DataDir = '',

    [ValidateRange(1, 10000)]
    [int]$LogLines = 100
)

Set-StrictMode -Version 2.0
$ErrorActionPreference = 'Stop'

$Root = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..\..'))
$ConsoleBin = Join-Path $Root 'target\release\coterm-headless.exe'
$WindowlessBin = Join-Path $Root 'target\release\coterm-headlessw.exe'
$TaskName = 'Coterm Headless Daemon'
if ([string]::IsNullOrWhiteSpace($DataDir)) {
    if ([string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) {
        throw 'LOCALAPPDATA is not set. Supply -DataDir explicitly.'
    }
    $DataDir = Join-Path $env:LOCALAPPDATA 'coterm-headless'
}
$DataDir = [IO.Path]::GetFullPath($DataDir)
$PidFile = Join-Path $DataDir 'coterm-headless.pid'
$RuntimeFile = Join-Path $DataDir 'daemon.json'
$AdminSecretFile = Join-Path $DataDir 'admin-secret'
$LogFile = Join-Path $DataDir 'daemon.log'
$ReverseConfigFile = Join-Path $DataDir 'reverse-tunnel.json'
$StartupShortcut = Join-Path ([Environment]::GetFolderPath('Startup')) 'Coterm Headless Daemon.lnk'
$InitialParameters = $PSBoundParameters

function Test-ReverseAlias {
    param([string]$Alias)
    return (-not [string]::IsNullOrEmpty($Alias)) -and $Alias.Length -le 512 -and
        -not $Alias.StartsWith('-') -and $Alias -notmatch '\s' -and $Alias -notmatch '[\x00-\x1f\x7f]'
}

function Test-ReversePort {
    param([int]$Value)
    return $Value -ge 18000 -and $Value -le 18999 -and $Value -ne 18420
}

function Get-ReverseConfiguration {
    $alias = $null
    $remotePort = 18421
    if (Test-Path -LiteralPath $ReverseConfigFile -PathType Leaf) {
        $saved = Get-Content -LiteralPath $ReverseConfigFile -Raw | ConvertFrom-Json
        $alias = [string]$saved.sshAlias
        $remotePort = [int]$saved.remotePort
    }
    if ($InitialParameters.ContainsKey('ReverseSsh')) {
        $alias = $ReverseSsh
    }
    if ($InitialParameters.ContainsKey('ReversePort') -and $null -ne $ReversePort) {
        $remotePort = [int]$ReversePort
    }
    if ([string]::IsNullOrEmpty($alias)) {
        if ($InitialParameters.ContainsKey('ReversePort')) {
            throw '-ReversePort requires -ReverseSsh (or a previously saved reverse tunnel).'
        }
        return $null
    }
    if (-not (Test-ReverseAlias -Alias $alias)) {
        throw 'Reverse SSH alias is invalid: no leading dash, whitespace, or control characters are allowed (maximum 512 characters).'
    }
    if (-not (Test-ReversePort -Value $remotePort)) {
        throw 'Reverse port must be within 18000-18999 and must not be 18420 (the default daemon port).'
    }
    return [pscustomobject]@{ SshAlias = $alias; RemotePort = $remotePort }
}

$ReverseConfiguration = Get-ReverseConfiguration

function Save-ReverseConfiguration {
    if ($null -eq $ReverseConfiguration) {
        Remove-Item -LiteralPath $ReverseConfigFile -Force -ErrorAction SilentlyContinue
        return
    }
    $config = [ordered]@{
        version = 1
        sshAlias = $ReverseConfiguration.SshAlias
        remotePort = $ReverseConfiguration.RemotePort
    }
    Set-Content -LiteralPath $ReverseConfigFile -Value ($config | ConvertTo-Json) -Encoding UTF8
}


function Quote-NativeArgument {
    param([Parameter(Mandatory = $true)][AllowEmptyString()][string]$Argument)

    if ($Argument.Length -gt 0 -and $Argument -notmatch '[\s"]') {
        return $Argument
    }
    $quoted = [Text.StringBuilder]::new()
    [void]$quoted.Append('"')
    $backslashes = 0
    foreach ($character in $Argument.ToCharArray()) {
        if ([int]$character -eq 92) {
            $backslashes += 1
            continue
        }
        if ([int]$character -eq 34) {
            if ($backslashes -gt 0) {
                [void]$quoted.Append([string]::new([char]92, $backslashes * 2))
            }
            [void]$quoted.Append('\"')
            $backslashes = 0
            continue
        }
        if ($backslashes -gt 0) {
            [void]$quoted.Append([string]::new([char]92, $backslashes))
            $backslashes = 0
        }
        [void]$quoted.Append($character)
    }
    if ($backslashes -gt 0) {
        [void]$quoted.Append([string]::new([char]92, $backslashes * 2))
    }
    [void]$quoted.Append('"')
    return $quoted.ToString()
}

function Join-NativeArguments {
    param([Parameter(Mandatory = $true)][string[]]$Arguments)
    return (($Arguments | ForEach-Object { Quote-NativeArgument -Argument $_ }) -join ' ')
}

function Get-DaemonArguments {
    $arguments = @('serve', '--port', [string]$Port, '--data-dir', $DataDir)
    if ($null -ne $ReverseConfiguration) {
        $arguments += @('--reverse-ssh', $ReverseConfiguration.SshAlias,
            '--reverse-port', [string]$ReverseConfiguration.RemotePort)
    }
    return $arguments
}

function Invoke-Build {
    Push-Location $Root
    try {
        Write-Host 'Building coterm-headless and coterm-headlessw (release)...'
        & cargo build --release -p coterm-remote --bins
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build failed with exit code $LASTEXITCODE."
        }
    }
    finally {
        Pop-Location
    }
}

function Test-Binaries {
    return ((Test-Path -LiteralPath $ConsoleBin -PathType Leaf) -and
        (Test-Path -LiteralPath $WindowlessBin -PathType Leaf))
}

function Ensure-Binaries {
    if (-not (Test-Binaries)) {
        Invoke-Build
    }
    if (-not (Test-Binaries)) {
        throw 'The release binaries were not produced. Run the build subcommand and inspect its output.'
    }
}

function Get-DaemonPid {
    if (-not (Test-Path -LiteralPath $PidFile -PathType Leaf)) {
        return $null
    }
    $processId = 0
    $value = (Get-Content -LiteralPath $PidFile -Raw).Trim()
    if (-not [int]::TryParse($value, [ref]$processId)) {
        return $null
    }
    return $processId
}

function Test-DaemonRunning {
    $processId = Get-DaemonPid
    if ($null -eq $processId) {
        return $false
    }
    $process = Get-Process -Id $processId -ErrorAction SilentlyContinue
    return ($null -ne $process)
}

function Invoke-Console {
    param([Parameter(Mandatory = $true)][string[]]$Arguments)
    & $ConsoleBin @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "coterm-headless failed with exit code $LASTEXITCODE. See $LogFile"
    }
}

function Wait-ForStartup {
    param([Parameter(Mandatory = $true)]$Process)
    $watch = [Diagnostics.Stopwatch]::StartNew()
    while ($watch.Elapsed.TotalSeconds -lt 15) {
        if ($Process.HasExited) {
            throw "The daemon exited during startup. See $LogFile"
        }
        if (Test-Path -LiteralPath $RuntimeFile -PathType Leaf) {
            try {
                $runtime = Get-Content -LiteralPath $RuntimeFile -Raw | ConvertFrom-Json
                if ([int]$runtime.pid -eq $Process.Id -and [int]$runtime.port -eq $Port) {
                    return $runtime
                }
            }
            catch {
                # The runtime file may be observed between truncate and rewrite.
            }
        }
        Start-Sleep -Milliseconds 100
    }
    throw "The daemon did not become ready within 15 seconds. See $LogFile"
}

function Start-Daemon {
    if (Test-DaemonRunning) {
        $processId = Get-DaemonPid
        Save-ReverseConfiguration
        Write-Host "coterm-headless is already running (pid $processId, 127.0.0.1:$Port)."
        Write-Host 'Reverse options were saved for autostart; stop and start again to apply changed options now.'
        return
    }
    Ensure-Binaries
    New-Item -ItemType Directory -Path $DataDir -Force | Out-Null
    foreach ($path in @($PidFile, $RuntimeFile, $AdminSecretFile)) {
        Remove-Item -LiteralPath $path -Force -ErrorAction SilentlyContinue
    }
    $argumentString = Join-NativeArguments -Arguments (Get-DaemonArguments)
    # coterm-headlessw is a Windows GUI-subsystem process, so this cannot create
    # a console. WindowStyle Hidden also covers launchers that inspect the flag.
    $process = Start-Process -FilePath $WindowlessBin -ArgumentList $argumentString `
        -WorkingDirectory $Root -WindowStyle Hidden -PassThru
    try {
        [void](Wait-ForStartup -Process $process)
    }
    catch {
        if (-not $process.HasExited) {
            Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
        }
        throw
    }
    Save-ReverseConfiguration
    Write-Host "Started coterm-headless (pid $($process.Id), 127.0.0.1:$Port)."
    Write-Host "Data directory: $DataDir"
    if ($null -ne $ReverseConfiguration) {
        Write-Host "Reverse tunnel target: 127.0.0.1:$($ReverseConfiguration.RemotePort) on $($ReverseConfiguration.SshAlias)"
    }
    # The GUI-subsystem daemon has no console, so request a fresh offer through
    # the loopback admin API. Only this short-lived pairing code is sensitive.
    Invoke-Console -Arguments @('pair', '--port', [string]$Port, '--data-dir', $DataDir)
}

function Stop-Daemon {
    if (-not (Test-DaemonRunning)) {
        Write-Host 'coterm-headless is not running.'
        Remove-Item -LiteralPath $PidFile -Force -ErrorAction SilentlyContinue
        return
    }
    $processId = Get-DaemonPid
    Ensure-Binaries
    Invoke-Console -Arguments @('stop', '--port', [string]$Port, '--data-dir', $DataDir)
    $watch = [Diagnostics.Stopwatch]::StartNew()
    while ((Get-Process -Id $processId -ErrorAction SilentlyContinue) -and $watch.Elapsed.TotalSeconds -lt 10) {
        Start-Sleep -Milliseconds 100
    }
    if (Get-Process -Id $processId -ErrorAction SilentlyContinue) {
        throw "Shutdown was requested but pid $processId is still running. See $LogFile"
    }
}

function Show-Status {
    if (Test-DaemonRunning) {
        Ensure-Binaries
        Invoke-Console -Arguments @('status', '--port', [string]$Port, '--data-dir', $DataDir)
        return
    }
    Write-Host 'coterm-headless is not running.'
    exit 1
}

function Show-Devices {
    Ensure-Binaries
    Invoke-Console -Arguments @('devices', 'list', '--port', [string]$Port, '--data-dir', $DataDir)
}

function New-PairingCode {
    Ensure-Binaries
    Invoke-Console -Arguments @('pair', '--port', [string]$Port, '--data-dir', $DataDir)
}

function Show-Logs {
    if (-not (Test-Path -LiteralPath $LogFile -PathType Leaf)) {
        throw "No daemon log exists at $LogFile"
    }
    Get-Content -LiteralPath $LogFile -Tail $LogLines
}

function Install-StartupShortcut {
    $startupDirectory = Split-Path -Parent $StartupShortcut
    New-Item -ItemType Directory -Path $startupDirectory -Force | Out-Null
    $shell = New-Object -ComObject WScript.Shell
    try {
        $shortcut = $shell.CreateShortcut($StartupShortcut)
        $shortcut.TargetPath = $WindowlessBin
        $shortcut.Arguments = Join-NativeArguments -Arguments (Get-DaemonArguments)
        $shortcut.WorkingDirectory = $Root
        $shortcut.WindowStyle = 7
        $shortcut.Description = 'Coterm loopback-only headless terminal daemon'
        $shortcut.Save()
    }
    finally {
        [void][Runtime.InteropServices.Marshal]::ReleaseComObject($shell)
    }
    Write-Host "Autostart installed with the current user's Startup shortcut: $StartupShortcut"
}

function Install-Autostart {
    Ensure-Binaries
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent().Name
    $action = New-ScheduledTaskAction -Execute $WindowlessBin `
        -Argument (Join-NativeArguments -Arguments (Get-DaemonArguments)) -WorkingDirectory $Root
    $trigger = New-ScheduledTaskTrigger -AtLogOn -User $identity
    $principal = New-ScheduledTaskPrincipal -UserId $identity -LogonType Interactive -RunLevel Limited
    $settings = New-ScheduledTaskSettingsSet -MultipleInstances IgnoreNew -StartWhenAvailable `
        -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -ExecutionTimeLimit ([TimeSpan]::Zero)
    try {
        Register-ScheduledTask -TaskName $TaskName -Action $action -Trigger $trigger `
            -Principal $principal -Settings $settings -Force | Out-Null
        Remove-Item -LiteralPath $StartupShortcut -Force -ErrorAction SilentlyContinue
        Write-Host "Autostart installed for $identity at logon (no administrator rights required)."
        Write-Host "Task Scheduler entry: $TaskName"
    }
    catch {
        Write-Warning "Task Scheduler registration was denied or unavailable; using a Startup shortcut instead."
        Install-StartupShortcut
    }
}

function Uninstall-Autostart {
    $removed = $false
    $task = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
    if ($null -ne $task) {
        Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false
        Write-Host "Autostart task removed: $TaskName"
        $removed = $true
    }
    if (Test-Path -LiteralPath $StartupShortcut -PathType Leaf) {
        Remove-Item -LiteralPath $StartupShortcut -Force
        Write-Host "Autostart shortcut removed: $StartupShortcut"
        $removed = $true
    }
    if (-not $removed) {
        Write-Host 'No Coterm headless autostart task or Startup shortcut is installed.'
    }
}

try {
    switch ($Command) {
        'start' { Start-Daemon }
        'stop' { Stop-Daemon }
        'status' { Show-Status }
        'pair' { New-PairingCode }
        'devices' { Show-Devices }
        'logs' { Show-Logs }
        'install-autostart' { Install-Autostart }
        'uninstall-autostart' { Uninstall-Autostart }
        'build' { Invoke-Build }
    }
}
catch {
    Write-Host "Error: $($_.Exception.Message)" -ForegroundColor Red
    exit 1
}
