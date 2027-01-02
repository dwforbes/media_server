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

  It asks what may be done to the videos, with what each thing costs.
  Pressing Enter at every question changes nothing in them. -NoQuestions
  answers that way by itself. -Configure asks again later.

  To update, run it again with no folders and the new programs beside it,
  or in the clone after a git pull. Settings, catalog and watch history
  stay as they are.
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
    # Go through the questions again on a server that is set up.
    [switch]$Configure,
    [switch]$NoQuestions,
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
$CanAsk = -not $NoQuestions -and -not ($Host.Name -eq 'ConsoleHost' -and [Console]::IsInputRedirected)

# What is asked about, and the settings each answer stands for.
$Options = @(
    @{
        Title   = 'Save subtitles as .srt files'
        About   = @(
            'Copies the subtitles inside a video to an .srt file beside it, which'
            'more players can show. Only where there is no .srt yet.'
            'Time:    reads each video that has them from end to end, once. In a'
            '         large library that can take many hours, and posters and plots'
            '         wait for it.'
            'Space:   next to none.'
            'Videos:  not changed.'
        )
        Answers = [ordered]@{
            yes = @{ 'enrich.extract_subtitles' = 'true' }
            no  = @{ 'enrich.extract_subtitles' = 'false' }
        }
    }
    @{
        Title   = 'Find intros and credits in TV episodes'
        About   = @(
            'So that they can be skipped when playing in a browser.'
            'Time:    decodes about 15 minutes of sound per episode, once.'
            'Space:   next to none.'
            'Videos:  not changed.'
        )
        Answers = [ordered]@{
            yes = @{ 'segments.auto' = 'true' }
            no  = @{ 'segments.auto' = 'false' }
        }
    }
    @{
        Title   = 'Clear titles inside videos, and fix the tag Apple players need'
        About   = @(
            "Some players show the title stored in a video, often a release name,"
            "instead of the library's. And some HEVC videos carry a tag that"
            'iPhones, iPads, Macs and Apple TVs refuse to play.'
            'Time:    a quick look at every video each time new media arrives.'
            'Space:   none.'
            'Videos:  a few bytes change in those that need it, old ones included.'
            '         This cannot be undone.'
        )
        Answers = [ordered]@{
            yes = @{ 'enrich.strip_titles' = 'true'; 'enrich.fix_hevc_tags' = 'true' }
            no  = @{ 'enrich.strip_titles' = 'false'; 'enrich.fix_hevc_tags' = 'false' }
        }
    }
    @{
        Title   = 'Put .srt subtitles inside .mp4 files'
        About   = @(
            'For players that do not look at .srt files.'
            'Time:    writes a full copy of every .mp4 that has an .srt beside it and'
            '         no subtitles inside, old ones included.'
            'Space:   next to none, but each copy needs room while it is made.'
            'Videos:  the copy replaces the video, with the same picture and sound.'
            '         This cannot be undone.'
        )
        Answers = [ordered]@{
            yes = @{ 'enrich.embed_subtitles' = 'true' }
            no  = @{ 'enrich.embed_subtitles' = 'false' }
        }
    }
    @{
        Title   = 'Convert .mkv files to .mp4'
        About   = @(
            'Browsers, iPhones and iPads mostly cannot play .mkv. The picture and sound'
            'are copied as they are. Where browsers cannot play the sound, a stereo'
            'track is added, also to .mp4 files that arrive from now on.'
            'Time:    writes a full copy of each video, slower with a track to add.'
            'Space:   about 85 MB per hour of video for each track added, and each'
            '         copy needs room while it is made.'
            'Videos:  THE .MKV IS DELETED once the .mp4 has been checked. Subtitles'
            '         lose their styling, and ones stored as pictures are dropped if'
            '         there is an .srt. A video .mp4 cannot hold is left alone.'
            '         This cannot be undone.'
            'Answers: new = only files that arrive from now on (a renamed or moved'
            '         one counts as new); all = every .mkv already here as well.'
        )
        Answers = [ordered]@{
            no  = @{ 'enrich.remux_mkv' = 'false'; 'enrich.remux_new_only' = 'false' }
            new = @{ 'enrich.remux_mkv' = 'true'; 'enrich.remux_new_only' = 'true' }
            all = @{ 'enrich.remux_mkv' = 'true'; 'enrich.remux_new_only' = 'false' }
        }
    }
    @{
        Title   = 'Raise quiet soundtracks'
        About   = @(
            'Some films are far quieter than everything else. Adds a louder copy of'
            'the soundtrack for players to pick first. Only for videos that arrive'
            'from now on.'
            'Time:    a minute or two of measuring per film, and a full copy of the'
            '         quiet ones.'
            'Space:   about 85 MB per hour of video, or 260 MB if it is in surround,'
            '         and each copy needs room while it is made.'
            'Videos:  the copy replaces the video, with the old soundtrack still in'
            '         it. This cannot be undone.'
        )
        Answers = [ordered]@{
            yes = @{ 'enrich.normalize_loudness' = 'true' }
            no  = @{ 'enrich.normalize_loudness' = 'false' }
        }
    }
)
$Steps = 'extract_subtitles', 'strip_titles', 'fix_hevc_tags', 'embed_subtitles', 'fix_frame_timing', 'remux_mkv', 'normalize_loudness'
# What the programs take to be on when the file does not say.
$OnUnlessSet = 'enrich.auto', 'enrich.extract_subtitles', 'enrich.fix_hevc_tags', 'segments.auto'

function Write-Text([string]$Path, [string[]]$Lines) {
    # UTF-8 with no byte order mark, which the programs would not expect.
    [IO.File]::WriteAllText($Path, ($Lines -join "`n") + "`n")
}

function ConvertTo-Toml([string]$Text) {
    '"' + $Text.Replace('\', '\\').Replace('"', '\"') + '"'
}

# The settings file is changed a line at a time, so that whatever else
# someone has put in it stays.
function Get-Setting([string[]]$Lines, [string]$Setting) {
    $section, $key = $Setting.Split('.')
    $in = $false
    foreach ($l in $Lines) {
        if ($l -match '^\s*\[') { $in = $l -match "^\s*\[\s*$section\s*\]" }
        elseif ($in -and $l -match "^\s*$key\s*=\s*([^#]*)") { return $Matches[1].Trim() }
    }
    if ($Setting -in $OnUnlessSet) { 'true' } else { 'false' }
}

function Edit-Setting([string[]]$Lines, [string]$Setting, [string]$Value) {
    $section, $key = $Setting.Split('.')
    $in = $false
    $done = $false
    $new = @(foreach ($l in $Lines) {
        if ($l -match '^\s*\[') { $in = $l -match "^\s*\[\s*$section\s*\]" }
        if ($in -and $l -match "^(\s*$key\s*=\s*)[^#]*?(\s*#.*)?$") {
            $Matches[1] + $Value + $Matches[2]
            $done = $true
        } else { $l }
    })
    if ($done) { return $new }
    $new = @(foreach ($l in $Lines) {
        $l
        if (-not $done -and $l -match "^\s*\[\s*$section\s*\]") {
            "$key = $Value"
            $done = $true
        }
    })
    if (-not $done) { $new += '', "[$section]", "$key = $Value" }
    $new
}

# One of the answers, or nothing for just Enter.
function Read-Answer([string[]]$Answers, [string]$Default) {
    while ($true) {
        $typed = (Read-Host "  $($Answers -join ' / ')  [$Default]").Trim()
        if (-not $typed) { return }
        $hit = @($Answers | Where-Object { $_.StartsWith($typed, [StringComparison]::OrdinalIgnoreCase) })
        if ($hit.Count -eq 1) { return $hit[0] }
        Write-Host "  Type $($Answers -join ' or '), or just Enter for: $Default"
    }
}

# The settings with the answers put in.
function Read-Options([string[]]$Lines) {
    $n = 0
    foreach ($o in $Options) {
        $now = 'as it is'
        foreach ($a in $o.Answers.Keys) {
            $want = $o.Answers[$a]
            if (-not ($want.Keys | Where-Object { (Get-Setting $Lines $_) -ne $want[$_] })) { $now = $a }
        }
        $n++
        Write-Host ''
        Write-Host "$n of $($Options.Count): $($o.Title)" -ForegroundColor Cyan
        $o.About | ForEach-Object { Write-Host "  $_" }
        $answer = Read-Answer @($o.Answers.Keys) $now
        if ($answer) {
            $want = $o.Answers[$answer]
            foreach ($s in $want.Keys) { $Lines = Edit-Setting $Lines $s $want[$s] }
        }
    }
    $Lines
}

# Enrichment has to run for any of the answers to count, and without a
# TMDB key it must not look for one.
function Edit-Enrichment([string[]]$Lines, [bool]$Lookups) {
    $any = $Lookups -or ($Steps | Where-Object { (Get-Setting $Lines "enrich.$_") -eq 'true' })
    $Lines = Edit-Setting $Lines 'enrich.skip_tmdb' $(if ($Lookups) { 'false' } else { 'true' })
    Edit-Setting $Lines 'enrich.auto' $(if ($any) { 'true' } else { 'false' })
}

function Read-Key([string]$OnEnter) {
    Write-Host ''
    Write-Host 'Posters, plots and ratings come from TMDB, which needs a free API key'
    Write-Host '(https://www.themoviedb.org/settings/api). They are saved beside the videos.'
    [Net.NetworkCredential]::new('', (Read-Host "TMDB API key, or just Enter $OnEnter" -AsSecureString)).Password.Trim()
}

function Find-Tool([string]$Tool) {
    $found = if ($Ffmpeg) { Join-Path $Ffmpeg "$Tool.exe" } else { (Get-Command "$Tool.exe" -ErrorAction SilentlyContinue).Source }
    if ($found -and (Test-Path -LiteralPath $found)) { $found }
}

# What was installed since this window opened is only on the PATH of new ones.
function Update-Path {
    $env:Path = (@($env:Path) + ('Machine', 'User' | ForEach-Object { [Environment]::GetEnvironmentVariable('Path', $_) }) | Where-Object { $_ }) -join ';'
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

# Something may hold on to a program for a moment after it has ended, such
# as a virus scanner.
function Move-Program([string]$From, [string]$To) {
    for ($try = 1; $true; $try++) {
        try {
            Move-Item -LiteralPath $From -Destination $To -Force
            return
        } catch {
            if ($try -ge 15) { throw }
            Start-Sleep -Seconds 1
        }
    }
}

# Puts the new programs, which are beside the old, in their place. All of
# them or none: the server can't read the catalog of another version's
# scanner.
function Switch-Programs {
    $switched = @()
    try {
        foreach ($p in $Programs) {
            $exe = Join-Path $Dir "$p.exe"
            if (Test-Path -LiteralPath $exe) { Move-Program $exe "$exe.old" }
            $switched += $exe
            Move-Program "$exe.new" $exe
        }
    } catch {
        $why = $_
        foreach ($exe in $switched) {
            if (Test-Path -LiteralPath "$exe.old") { Move-Program "$exe.old" $exe }
        }
        throw $why
    }
}

# Where the server listens, which may have been changed: the port, and the
# address to reach it at from here.
function Get-Listening {
    $bind = '0.0.0.0:8200'
    foreach ($l in @(Get-Content -LiteralPath $ServerConfig -ErrorAction SilentlyContinue)) {
        if ($l -match '^\s*\[') { break }
        if ($l -match '^\s*bind\s*=\s*["'']([^"'']+:\d+)["'']') { $bind = $Matches[1] }
    }
    $at = $bind.LastIndexOf(':')
    $ip = $bind.Substring(0, $at)
    if ($ip -eq '0.0.0.0') { $ip = '127.0.0.1' }
    if ($ip -eq '[::]') { $ip = '[::1]' }
    @{ Ip = $ip; Port = [int]$bind.Substring($at + 1) }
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
    $files = @($Programs | ForEach-Object { $exe = Join-Path $Dir "$_.exe"; $exe, "$exe.new", "$exe.old" }) + $ScannerConfig, $ServerConfig, $RelayConfig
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
if ($Configure -and -not $hasServer) {
    throw "-Configure is for a server that is set up, and there is none here. Name the folders the media is in and it asks the same questions."
}
if ($Configure -and -not $CanAsk) { throw '-Configure asks questions, and nobody can answer them here.' }
if (-not $folders -and -not $hasServer -and -not $Relay -and -not (Test-Path $RelayConfig)) {
    throw "Name the folders the media is in, for example: -Movies 'D:\Movies' -Tv 'D:\TV Shows'"
}
foreach ($f in $folders) {
    if (-not (Test-Path -LiteralPath $f.path -PathType Container)) { throw "There is no folder $($f.path)" }
    $f.path = (Resolve-Path -LiteralPath $f.path).ProviderPath
}
$wantServer = $hasServer -or $folders
$wantRelay = $Relay -or (Test-Path $RelayConfig)

$source = $PSScriptRoot
$build = -not (Test-Path (Join-Path $source 'media-server.exe'))
if ($build) {
    $repo = Split-Path $PSScriptRoot
    if (-not (Test-Path (Join-Path $repo 'Cargo.toml'))) {
        throw "The programs aren't beside this script, and it isn't in a clone of the repo to build them from."
    }
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        throw 'Rust is needed to build the programs. Get it from https://rustup.rs and accept the Visual Studio parts it offers. Then open a new PowerShell window as administrator and run this again.'
    }
}

if ($folders) {
    $tools = 'ffmpeg', 'ffprobe'
    if (-not $Ffmpeg) { Update-Path }
    $missing = @($tools | Where-Object { -not (Find-Tool $_) })
    if ($missing -and -not $Ffmpeg -and $CanAsk -and (Get-Command winget -ErrorAction SilentlyContinue)) {
        Write-Host 'ffmpeg, which reads and converts the videos, is needed and is not here.'
        Write-Host 'Install it now with winget (Gyan.FFmpeg)?'
        if ((Read-Answer 'yes', 'no' 'yes') -ne 'no') {
            winget install --id Gyan.FFmpeg -e --source winget
            Update-Path
        }
    }
    $tools = foreach ($t in $tools) {
        $found = Find-Tool $t
        if (-not $found) {
            throw "$t.exe is needed and isn't here. Run: winget install Gyan.FFmpeg   Then open a new PowerShell window as administrator and run this again."
        }
        $found
    }
}

# Every question comes before the build, which takes a while.
if ($folders) {
    $db = ConvertTo-Toml (Join-Path $Library 'media.db')
    $scanner = @(
        '# What each setting does: media-scanner.example.toml in the repo.'
        '# Run install-windows.ps1 again, with no folders, after changing this,'
        '# or with -Configure to be asked about the settings again.'
        "db_path = $db"
        "ffprobe_path = $(ConvertTo-Toml $tools[1])"
        ''
        '[enrich]'
        'auto = false'
        'skip_tmdb = true'
        "api_key_file = $(ConvertTo-Toml $KeyFile)"
        "ffmpeg_path = $(ConvertTo-Toml $tools[0])"
        'extract_subtitles = false'
        'strip_titles = false'
        'fix_hevc_tags = false'
        'embed_subtitles = false'
        'remux_mkv = false'
        'remux_new_only = false'
        'normalize_loudness = false'
        ''
        '[segments]'
        'auto = true'
        foreach ($f in $folders) {
            ''
            '[[roots]]'
            "path = $(ConvertTo-Toml $f.path)"
            "kind = `"$($f.kind)`""
        }
    )
    if ($CanAsk) {
        $key = Read-Key 'for none'
        $scanner = Edit-Enrichment (Read-Options $scanner) ([bool]$key)
    }
} elseif ($Configure) {
    # Two lines an earlier version of this wrote, which may stop being true.
    $scanner = @([IO.File]::ReadAllLines($ScannerConfig) | Where-Object {
        $_ -notin '# Adds .nfo, poster and .srt files beside the videos. The settings that', '# would change the videos themselves are off.'
    })
    $lookups = (Get-Setting $scanner 'enrich.auto') -eq 'true' -and (Get-Setting $scanner 'enrich.skip_tmdb') -ne 'true'
    if ((Get-Setting $scanner 'enrich.auto') -ne 'true') {
        # Nothing it says about the videos is happening, so none of it is
        # what Enter should keep.
        foreach ($s in $Steps + 'remux_new_only') { $scanner = Edit-Setting $scanner "enrich.$s" 'false' }
    }
    $key = Read-Key $(if ($lookups) { 'to keep the one there is' } else { 'for none' })
    if ($key) { $scanner = Edit-Setting $scanner 'enrich.api_key_file' (ConvertTo-Toml $KeyFile) }
    $scanner = Edit-Enrichment (Read-Options $scanner) ($key -or $lookups)
}

if ($build) {
    Write-Host ''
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

New-Item -ItemType Directory -Force -Path $Dir | Out-Null
foreach ($p in $Programs) {
    $new = Join-Path $Dir "$p.exe.new"
    Copy-Item (Join-Path $source "$p.exe") $new -Force
    Unblock-File $new
}

Remove-Installed
$problem = $null
try { Switch-Programs } catch {
    if (-not $hasServer -and -not (Test-Path $RelayConfig)) { throw }
    # What was here runs again, without the new settings: it may not know
    # them.
    $problem = $_
    $key = $scanner = $folders = $Relay = $null
    $wantServer = $hasServer
    $wantRelay = Test-Path $RelayConfig
}
Remove-Item -Path ($Programs | ForEach-Object { Join-Path $Dir "$_.exe.new"; Join-Path $Dir "$_.exe.old" }) -ErrorAction SilentlyContinue

if ($wantServer) {
    New-Item -ItemType Directory -Force -Path $Library | Out-Null
    # The key and everyone's watch history: for this account, administrators
    # and the system only.
    icacls $Library /inheritance:r /grant:r "${Me}:(OI)(CI)F" '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-18:(OI)(CI)F' | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "Could not set who may use $Library." }
}
if ($key) { Write-Text $KeyFile $key }
if ($scanner) { Write-Text $ScannerConfig $scanner }
if ($hasServer) {
    # Has the scanner run enrichment though no media is new: new programs
    # may look up more than the old did, the settings may have changed, and
    # a run may have been stopped halfway.
    Write-Text (Join-Path $Library 'enrich.pending') 'install-windows.ps1'
}
if ($folders) {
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
    $listening = Get-Listening
    Open-Port 'Media server' 'media-server' TCP $listening.Port
    Open-Port 'Media server' 'media-server' UDP 1900
    Start-ScheduledTask -TaskName 'Media scanner'
    $server = Wait-Page "http://$($listening.Ip):$($listening.Port)/device.xml" 'Media server'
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
        Write-Host "The server is running: http://${env:COMPUTERNAME}:$($listening.Port)/"
        Write-Host "Titles appear as the first scan reaches them. Its log is $scannerLog"
        if ((Get-ScheduledTask -TaskName 'Media scanner').State -ne 'Running') {
            Write-Warning 'The scanner has stopped. The end of its log:'
            if (Test-Path $scannerLog) { Get-Content $scannerLog -Tail 4 }
        } elseif ($scanner -and (Get-Setting $scanner 'enrich.auto') -eq 'true') {
            Write-Host 'Work on the videos starts once a scan has finished, and is in the same log.'
        }
        if ($scanner) { Write-Host 'To change the answers later, run this with -Configure.' }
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
if ($problem) {
    throw "The new programs could not take the place of the old, so the old ones are running again, with the settings they had. Run this again to retry. What went wrong: $problem"
}
