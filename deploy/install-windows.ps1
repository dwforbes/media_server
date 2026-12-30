<#
.SYNOPSIS
  Installs the media server on Windows, to run from boot.

.DESCRIPTION
  In PowerShell opened as administrator, in the folder this is in:

    Set-ExecutionPolicy -Scope Process Bypass -Force
    .\install-windows.ps1 -Movies 'D:\Movies' -Tv 'D:\TV Shows' -Music 'E:\Music'

  Name only the kinds there are; several folders go 'D:\Movies','E:\Films'.
  With -Relay 192.168.0.10 it also announces the media server at that
  address, on another machine, to players on this one's network. -Relay
  alone installs just that.

  To update, run it again with no folders and the new programs beside it.
  -Uninstall takes everything out except the catalog and watch history.

  The programs are the ones beside this script (build-windows.sh makes
  them on a Mac). If there are none and this is a clone of the repo, they
  are built here, which needs Rust.

  The server and scanner run as scheduled tasks under the account that
  installs them, as an ordinary user, so they can reach what that account
  can. The announcer needs no files and runs as Local Service. No one has
  to be signed in, and no password is stored.
#>
#Requires -Version 5.1
#Requires -RunAsAdministrator
[CmdletBinding()]
param(
    [string[]]$Movies = @(),
    [string[]]$Tv = @(),
    [string[]]$Music = @(),
    # What players call this server.
    [string]$Name = "$env:COMPUTERNAME media",
    # This PC's address on the network, if it picks the wrong one of several.
    [ipaddress]$Address,
    # The folder ffmpeg.exe and ffprobe.exe are in, if not on the PATH.
    [string]$Ffmpeg,
    [ipaddress]$Relay,
    [ValidateRange(1, 65535)][int]$RelayPort = 8200,
    [switch]$Uninstall
)
$ErrorActionPreference = 'Stop'
$given = @($PSBoundParameters.Keys)

# Program Files, because only administrators can change what is there.
$Dir = Join-Path $env:ProgramFiles 'MediaServer'
$ScannerConfig = Join-Path $Dir 'scanner.toml'
$ServerConfig = Join-Path $Dir 'server.toml'
$RelayConfig = Join-Path $Dir 'announcer.toml'
$Data = Join-Path $env:ProgramData 'MediaServer'
$Library = Join-Path $Data 'library'
$RelayData = Join-Path $Data 'announcer'
$KeyFile = Join-Path $Library 'tmdb.key'
$Programs = 'media-server', 'media-scanner', 'media-enrich', 'media-announcer'
$Tasks = 'Media server', 'Media scanner', 'Media announcer'
$Me = [Security.Principal.WindowsIdentity]::GetCurrent().Name

function Write-Text([string]$Path, [string[]]$Lines) {
    # UTF-8 with no byte order mark, which the programs would not expect.
    [IO.File]::WriteAllText($Path, ($Lines -join "`n") + "`n")
}

function ConvertTo-Toml([string]$Text) {
    '"' + $Text.Replace('\', '\\').Replace('"', '\"') + '"'
}

# Ends the tasks and what they had running, and waits for it: a program
# can't be replaced until it has ended.
function Remove-Installed {
    foreach ($t in $Tasks) {
        if (Get-ScheduledTask -TaskName $t -ErrorAction SilentlyContinue) {
            Stop-ScheduledTask -TaskName $t
            Unregister-ScheduledTask -TaskName $t -Confirm:$false
        }
        Remove-NetFirewallRule -Group $t -ErrorAction SilentlyContinue
    }
    $left = @(Get-Process -Name $Programs -ErrorAction SilentlyContinue |
        Where-Object { $_.Path -and (Split-Path $_.Path) -eq $Dir })
    if ($left) {
        $left | Stop-Process -Force -ErrorAction SilentlyContinue
        $left | Wait-Process -Timeout 15
    }
}

# Started at boot, and every five minutes if it isn't running: that brings
# it back after a crash, and after a "fast startup", which isn't a boot.
function Install-Task([string]$Task, [string]$About, [string]$Program, [string]$Config, [string]$Log, $Principal, [int]$Priority) {
    $spec = @{
        TaskName    = $Task
        Description = $About
        Action      = New-ScheduledTaskAction -Execute (Join-Path $Dir "$Program.exe") -Argument "--config `"$Config`" --log-file `"$Log`""
        Trigger     = @(
            New-ScheduledTaskTrigger -AtStartup
            New-ScheduledTaskTrigger -Once -At (Get-Date).Date -RepetitionInterval (New-TimeSpan -Minutes 5)
        )
        Principal   = $Principal
        Settings    = New-ScheduledTaskSettingsSet -MultipleInstances IgnoreNew -ExecutionTimeLimit ([TimeSpan]::Zero) `
            -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable -Priority $Priority
    }
    Register-ScheduledTask @spec | Out-Null
}

# Open on any kind of network (Windows files many home ones under Public),
# but only to addresses that can't be on the internet.
function Open-Port([string]$Group, [string]$Program, [string]$Protocol, [int]$Port) {
    New-NetFirewallRule -Group $Group -DisplayName "$Group ($Protocol $Port)" -Direction Inbound -Action Allow -Profile Any `
        -Program (Join-Path $Dir "$Program.exe") -Protocol $Protocol -LocalPort $Port `
        -RemoteAddress 'LocalSubnet', '10.0.0.0/8', '172.16.0.0/12', '192.168.0.0/16' | Out-Null
}

# The status a page answers with, 0 for no answer, trying for a while.
function Wait-Page([string]$Url, [string]$Task) {
    $status = 0
    $until = (Get-Date).AddSeconds(30)
    do {
        # Again each time: the server gives up until there is a catalog.
        Start-ScheduledTask -TaskName $Task
        Start-Sleep -Seconds 1
        try {
            $status = [int](Invoke-WebRequest $Url -UseBasicParsing -TimeoutSec 3).StatusCode
        } catch {
            $status = if ($_.Exception.Response) { [int]$_.Exception.Response.StatusCode } else { 0 }
        }
    } until ($status -eq 200 -or (Get-Date) -gt $until)
    $status
}

if ($Uninstall) {
    Remove-Installed
    $files = @($Programs | ForEach-Object { Join-Path $Dir "$_.exe" }) + $ScannerConfig, $ServerConfig, $RelayConfig
    Remove-Item -Path $files -ErrorAction SilentlyContinue
    if ((Test-Path $Dir) -and -not (Get-ChildItem $Dir -Force)) { Remove-Item $Dir }
    Write-Host "Removed. The catalog, watch history and logs are still in $Data"
    return
}

# Everything that can be wrong is found before anything running is stopped.
$folders = @(
    foreach ($f in $Movies) { @{ kind = 'movies'; path = $f } }
    foreach ($f in $Tv) { @{ kind = 'tv'; path = $f } }
    foreach ($f in $Music) { @{ kind = 'music'; path = $f } }
)
$hasServer = Test-Path $ScannerConfig
$settings = @($given | Where-Object { $_ -in 'Movies', 'Tv', 'Music', 'Name', 'Address', 'Ffmpeg' })
if ($hasServer -and $settings) {
    throw "The server is already set up. To change its folders, edit $ScannerConfig as administrator, and for the rest $ServerConfig. Then run this again without -$($settings -join ', -')."
}
if (-not $folders -and -not $hasServer -and -not $Relay -and -not (Test-Path $RelayConfig)) {
    throw "Name the folders the media is in, for example: -Movies 'D:\Movies' -Tv 'D:\TV Shows'"
}
foreach ($f in $folders) {
    if (-not (Test-Path -LiteralPath $f.path -PathType Container)) { throw "There is no folder $($f.path)" }
    $f.path = (Resolve-Path -LiteralPath $f.path).ProviderPath
}
$wantServer = $hasServer -or $folders
$wantRelay = $Relay -or (Test-Path $RelayConfig)

if ($folders) {
    $tools = foreach ($t in 'ffmpeg', 'ffprobe') {
        $found = if ($Ffmpeg) { Join-Path $Ffmpeg "$t.exe" } else { (Get-Command "$t.exe" -ErrorAction SilentlyContinue).Source }
        if (-not $found -or -not (Test-Path -LiteralPath $found)) {
            throw "$t.exe is needed and isn't here. Run: winget install Gyan.FFmpeg   Then open a new PowerShell window as administrator and run this again."
        }
        $found
    }
}

$source = $PSScriptRoot
if (-not (Test-Path (Join-Path $source 'media-server.exe'))) {
    $repo = Split-Path $PSScriptRoot
    if (-not (Test-Path (Join-Path $repo 'Cargo.toml'))) {
        throw "The programs aren't beside this script, and it isn't in a clone of the repo to build them from."
    }
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        throw 'Rust is needed to build the programs. Get it from https://rustup.rs and accept the Visual Studio parts it offers. Then open a new PowerShell window as administrator and run this again.'
    }
    Write-Host 'Building the programs. The first time takes a while.'
    Push-Location $repo
    try { cargo build --release } finally { Pop-Location }
    if ($LASTEXITCODE -ne 0) { throw 'The build failed.' }
    $source = Join-Path $repo 'target\release'
}
foreach ($p in $Programs) {
    & (Join-Path $source "$p.exe") --help | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "$p.exe does not run on this machine." }
}

if ($folders) {
    Write-Host 'Posters, plots and ratings come from TMDB, which needs a free API key'
    Write-Host '(https://www.themoviedb.org/settings/api). They are saved beside the videos.'
    $key = [Net.NetworkCredential]::new('', (Read-Host 'TMDB API key, or just Enter for none' -AsSecureString)).Password.Trim()
}

Remove-Installed

New-Item -ItemType Directory -Force -Path $Dir | Out-Null
foreach ($p in $Programs) {
    Copy-Item (Join-Path $source "$p.exe") $Dir -Force
    Unblock-File (Join-Path $Dir "$p.exe")
}

if ($wantServer) {
    New-Item -ItemType Directory -Force -Path $Library | Out-Null
    # The key and everyone's watch history: for this account, administrators
    # and the system only.
    icacls $Library /inheritance:r /grant:r "${Me}:(OI)(CI)F" '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-18:(OI)(CI)F' | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "Could not set who may use $Library." }
}
if ($folders) {
    $db = ConvertTo-Toml (Join-Path $Library 'media.db')
    if ($key) { Write-Text $KeyFile $key }
    Write-Text $ScannerConfig @(
        '# What each setting does: media-scanner.example.toml in the repo.'
        '# Run install-windows.ps1 again, with no folders, after changing this.'
        "db_path = $db"
        "ffprobe_path = $(ConvertTo-Toml $tools[1])"
        ''
        '# Adds .nfo, poster and .srt files beside the videos. The settings that'
        '# would change the videos themselves are off.'
        '[enrich]'
        "auto = $(if ($key) { 'true' } else { 'false' })"
        "api_key_file = $(ConvertTo-Toml $KeyFile)"
        "ffmpeg_path = $(ConvertTo-Toml $tools[0])"
        'extract_subtitles = true'
        'strip_titles = false'
        'embed_subtitles = false'
        'remux_mkv = false'
        'fix_hevc_tags = false'
        foreach ($f in $folders) {
            ''
            '[[roots]]'
            "path = $(ConvertTo-Toml $f.path)"
            "kind = `"$($f.kind)`""
        }
    )
    Write-Text $ServerConfig @(
        '# What each setting does: media-server.example.toml in the repo.'
        '# Run install-windows.ps1 again, with no folders, after changing this.'
        "db_path = $db"
        "friendly_name = $(ConvertTo-Toml $Name)"
        'bind = "0.0.0.0:8200"'
        $(if ($Address) { "advertise_ip = `"$Address`"" } else { '#advertise_ip = "192.168.0.20"' })
        "ffmpeg_path = $(ConvertTo-Toml $tools[0])"
        "ffprobe_path = $(ConvertTo-Toml $tools[1])"
    )
}
if ($Relay) {
    Write-Text $RelayConfig @(
        '# The media server, on another machine, that this one announces.'
        "advertise_ip = `"$Relay`""
        "bind = `"0.0.0.0:$RelayPort`""
    )
}

if ($wantServer) {
    $asMe = New-ScheduledTaskPrincipal -UserId $Me -LogonType S4U -RunLevel Limited
    $scannerLog = Join-Path $Library 'scanner.log'
    $serverLog = Join-Path $Library 'server.log'
    # 7 is what tasks get by default and gives way to other programs; 5 is
    # what programs normally run at, so that playback doesn't stutter.
    Install-Task 'Media scanner' 'Keeps the media catalog up to date.' 'media-scanner' $ScannerConfig $scannerLog $asMe 7
    Install-Task 'Media server' 'Serves the media to players on the network.' 'media-server' $ServerConfig $serverLog $asMe 5
    Open-Port 'Media server' 'media-server' TCP 8200
    Open-Port 'Media server' 'media-server' UDP 1900
    Start-ScheduledTask -TaskName 'Media scanner'
    $server = Wait-Page 'http://127.0.0.1:8200/device.xml' 'Media server'
}
if ($wantRelay) {
    New-Item -ItemType Directory -Force -Path $RelayData | Out-Null
    # S-1-5-19 is Local Service, whatever Windows' language calls it.
    icacls $RelayData /grant '*S-1-5-19:(OI)(CI)M' | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "Could not let the announcer write to $RelayData." }
    $relayLog = Join-Path $RelayData 'announcer.log'
    $asService = New-ScheduledTaskPrincipal -UserId 'LOCALSERVICE' -LogonType ServiceAccount
    Install-Task 'Media announcer' 'Tells players here about the media server on another machine.' 'media-announcer' $RelayConfig $relayLog $asService 7
    Open-Port 'Media announcer' 'media-announcer' TCP 8201
    Open-Port 'Media announcer' 'media-announcer' UDP 1900
    $announcer = Wait-Page 'http://127.0.0.1:8201/device.xml' 'Media announcer'
}

Write-Host ''
if ($wantServer) {
    if ($server -eq 200) {
        Write-Host "The server is running: http://${env:COMPUTERNAME}:8200/"
        Write-Host "Titles appear as the first scan reaches them. Its log is $scannerLog"
    } else {
        Write-Warning "The server is installed but not answering. The logs are $serverLog and $scannerLog"
        foreach ($l in $scannerLog, $serverLog) { if (Test-Path $l) { Get-Content $l -Tail 4 } }
    }
}
if ($wantRelay) {
    switch ($announcer) {
        200 { Write-Host 'The announcer is running and has found the other server.' }
        503 { Write-Warning 'The announcer is running but cannot reach the other server. It tries again every two minutes; check the address if that does not help.' }
        default { Write-Warning "The announcer is installed but not answering. The log is $relayLog" }
    }
}
Write-Host 'It all starts by itself when Windows does.'
