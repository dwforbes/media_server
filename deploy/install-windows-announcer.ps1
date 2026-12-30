<#
.SYNOPSIS
  Installs the media-server announcer on Windows, to run from boot.

.DESCRIPTION
  Run in PowerShell opened as administrator. The first time, name the
  media server:

    powershell -ExecutionPolicy Bypass -File install-windows-announcer.ps1 -Server 192.168.0.10

  To update, run it again with the new media-announcer.exe beside it;
  -Server is remembered. To remove everything it set up, use -Uninstall.

  The program is the media-announcer.exe beside this script (made on the
  Mac by build-windows-announcer.sh), or whatever -Exe names. Failing
  both, it is built here from the repo, which needs Rust.

  It runs as a scheduled task under Local Service, an account with few
  rights and no password. No one has to be signed in.
#>
#Requires -Version 5.1
#Requires -RunAsAdministrator
[CmdletBinding()]
param(
    # The media server's address (advertise_ip in its config).
    [ipaddress]$Server,
    [ValidateRange(1, 65535)][int]$Port = 8200,
    [string]$Exe,
    [switch]$Uninstall
)
$ErrorActionPreference = 'Stop'

$Name = 'Media announcer'
# Program Files, because only administrators can change what is there.
$Dir = Join-Path $env:ProgramFiles 'MediaServer'
$Bin = Join-Path $Dir 'media-announcer.exe'
$Config = Join-Path $Dir 'media-server.toml'
$LogDir = Join-Path $env:ProgramData 'MediaServer'
$Log = Join-Path $LogDir 'media-announcer.log'

function Remove-Announcer {
    if (Get-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue) {
        Stop-ScheduledTask -TaskName $Name
        Unregister-ScheduledTask -TaskName $Name -Confirm:$false
    }
    # The file can't be replaced until the program has let go of it.
    Get-Process -Name 'media-announcer' -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -eq $Bin } |
        Wait-Process -Timeout 15
    Remove-NetFirewallRule -Group $Name -ErrorAction SilentlyContinue
}

if ($Uninstall) {
    Remove-Announcer
    Remove-Item -Path $Bin, $Config, $Log -ErrorAction SilentlyContinue
    foreach ($d in $Dir, $LogDir) {
        if ((Test-Path $d) -and -not (Get-ChildItem $d -Force)) { Remove-Item $d }
    }
    Write-Host 'Announcer removed.'
    return
}

# Everything that can be wrong is found before the old one is stopped.
if (-not $Server -and -not (Test-Path $Config)) {
    throw 'Name the media server the first time, for example: -Server 192.168.0.10'
}
if (-not $Exe) {
    $Exe = Join-Path $PSScriptRoot 'media-announcer.exe'
    if (-not (Test-Path $Exe)) {
        $repo = Split-Path $PSScriptRoot
        if (-not (Test-Path (Join-Path $repo 'Cargo.toml')) -or -not (Get-Command cargo -ErrorAction SilentlyContinue)) {
            throw "There is no media-announcer.exe beside this script, and it can't be built here (that needs the repo and Rust)."
        }
        Push-Location $repo
        try { cargo build --release -p media-announcer } finally { Pop-Location }
        if ($LASTEXITCODE -ne 0) { throw 'The build failed.' }
        $Exe = Join-Path $repo 'target\release\media-announcer.exe'
    }
}
& $Exe --help | Out-Null
if ($LASTEXITCODE -ne 0) { throw "$Exe does not run on this machine." }

Remove-Announcer

New-Item -ItemType Directory -Force -Path $Dir, $LogDir | Out-Null
Copy-Item $Exe $Bin -Force
Unblock-File $Bin
if ($Server) {
    Set-Content -Path $Config -Encoding ascii -Value @(
        '# The media server this machine announces.'
        "advertise_ip = `"$Server`""
        "bind = `"0.0.0.0:$Port`""
    )
}
# S-1-5-19 is Local Service, whatever Windows' language calls it.
icacls $LogDir /grant '*S-1-5-19:(OI)(CI)M' | Out-Null
if ($LASTEXITCODE -ne 0) { throw "Could not let the announcer write to $LogDir." }

# Searches from players, and their request for the server's description.
# On any kind of network (Windows files many home ones under Public), but
# only from devices on it.
$rule = @{ Group = $Name; Direction = 'Inbound'; Action = 'Allow'; Profile = 'Any'; RemoteAddress = 'LocalSubnet'; Program = $Bin }
New-NetFirewallRule @rule -DisplayName "$Name (search)" -Protocol UDP -LocalPort 1900 | Out-Null
New-NetFirewallRule @rule -DisplayName "$Name (description)" -Protocol TCP -LocalPort 8201 | Out-Null

# Started at boot, and every five minutes if it isn't running: that brings
# it back after a crash, and after a "fast startup", which isn't a boot.
$task = @{
    TaskName    = $Name
    Description = 'Tells players on this network where the media server is.'
    Action      = New-ScheduledTaskAction -Execute $Bin -Argument "--config `"$Config`" --log-file `"$Log`""
    Trigger     = @(
        New-ScheduledTaskTrigger -AtStartup
        New-ScheduledTaskTrigger -Once -At (Get-Date).Date -RepetitionInterval (New-TimeSpan -Minutes 5)
    )
    Principal   = New-ScheduledTaskPrincipal -UserId 'LOCALSERVICE' -LogonType ServiceAccount
    Settings    = New-ScheduledTaskSettingsSet -MultipleInstances IgnoreNew -ExecutionTimeLimit ([TimeSpan]::Zero) `
        -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable
}
Register-ScheduledTask @task | Out-Null
Start-ScheduledTask -TaskName $Name

# It answers here once it is up: 200 when it has found the server.
$status = 0
$until = (Get-Date).AddSeconds(20)
do {
    Start-Sleep -Seconds 1
    try {
        $status = [int](Invoke-WebRequest 'http://127.0.0.1:8201/device.xml' -UseBasicParsing -TimeoutSec 3).StatusCode
    } catch {
        $status = if ($_.Exception.Response) { [int]$_.Exception.Response.StatusCode } else { 0 }
    }
} until ($status -eq 200 -or (Get-Date) -gt $until)

if (Test-Path $Log) { Get-Content $Log -Tail 6 }
Write-Host ''
switch ($status) {
    200 { Write-Host 'Installed and announcing. It starts by itself when Windows does.' }
    503 { Write-Warning 'Installed and running, but it cannot reach the media server. It tries again every two minutes; check the address if that does not help.' }
    default { Write-Warning "Installed, but it is not answering on port 8201. The log is $Log" }
}
