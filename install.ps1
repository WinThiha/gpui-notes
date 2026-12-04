# Installs Notes for the current user: no administrator rights needed.
#
#   install.ps1                 download the latest release and install it
#   install.ps1 -Build          build from this source folder and install that
#   install.ps1 -Hotkey ''      no shortcut key (default: Ctrl+Alt+N)
#   install.ps1 -Startup        start Notes minimized when Windows starts
#   install.ps1 -McpClients ... register notes-mcp in AI clients (e.g. detected, claude-code,cursor)
#   install.ps1 -McpReadOnly    register notes-mcp with --read-only
#   install.ps1 -Uninstall      remove the app and its shortcut (notes are kept)
#
# Afterwards press the shortcut key anywhere, or press Win and type "Notes".
param(
    [switch]$Build,
    [switch]$Uninstall,
    [string]$Hotkey = 'Ctrl+Alt+N',
    [switch]$Startup,
    [string[]]$McpClients,
    [switch]$McpReadOnly
)

$ErrorActionPreference = 'Stop'
$dir = Join-Path $env:LOCALAPPDATA 'Programs\Notes'
$exe = Join-Path $dir 'notes.exe'
$mcpExe = Join-Path $dir 'notes-mcp.exe'
$link = Join-Path ([Environment]::GetFolderPath('Programs')) 'Notes.lnk'
$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'

function Stop-RunningNotes {
    if (-not (Test-Path -LiteralPath $exe)) { return }

    $quitDir = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
    $quitArgFile = Join-Path $quitDir '--quit-all'
    try {
        New-Item -ItemType Directory -Path $quitDir | Out-Null
        # Older versions would open --quit-all as a folder. A file blocks that.
        New-Item -ItemType File -Path $quitArgFile | Out-Null
        Start-Process -FilePath $exe -ArgumentList '--quit-all' -WorkingDirectory $quitDir -WindowStyle Hidden -ErrorAction SilentlyContinue

        $deadline = [DateTime]::UtcNow.AddSeconds(3)
        while (Get-Process -Name notes -ErrorAction SilentlyContinue | Where-Object Path -EQ $exe) {
            if ([DateTime]::UtcNow -ge $deadline) { break }
            Start-Sleep -Milliseconds 100
        }
    } finally {
        Remove-Item -LiteralPath $quitArgFile, $quitDir -ErrorAction SilentlyContinue
    }
}

if ($Uninstall) {
    Stop-RunningNotes
    Remove-Item $link -ErrorAction SilentlyContinue
    try {
        if (Test-Path $dir) { Remove-Item $dir -Recurse -Force }
    } catch {
        throw "Could not remove $dir. Close Notes and run this again."
    }
    Remove-ItemProperty -LiteralPath $runKey -Name GpuiNotes -ErrorAction SilentlyContinue
    Write-Host 'Notes is removed. Your notes folder was not touched.'
    return
}

New-Item -ItemType Directory -Force $dir | Out-Null
$new = Join-Path $dir 'notes.new.exe'
$newMcp = Join-Path $dir 'notes-mcp.new.exe'
$hasMcp = $false
if ($Build) {
    & (Join-Path $PSScriptRoot 'build.ps1')
    Copy-Item (Join-Path $PSScriptRoot 'target\release\notes-mcp.exe') $newMcp -Force
    Copy-Item (Join-Path $PSScriptRoot 'target\release\notes.exe') $new -Force
    $hasMcp = $true
} else {
    Write-Host 'Downloading Notes...'
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    $url = 'https://github.com/WinThiha/gpui-notes/releases/latest/download'
    $ProgressPreference = 'SilentlyContinue'
    Invoke-WebRequest "$url/notes.exe" -OutFile $new -UseBasicParsing
    try {
        Invoke-WebRequest "$url/notes-mcp.exe" -OutFile $newMcp -UseBasicParsing
        $hasMcp = $true
    } catch {
        Remove-Item -LiteralPath $newMcp -ErrorAction SilentlyContinue
        $response = $_.Exception.Response
        if ($null -eq $response -or $response.StatusCode -ne [Net.HttpStatusCode]::NotFound) {
            Remove-Item -LiteralPath $new -ErrorAction SilentlyContinue
            throw "Could not download notes-mcp.exe. $($_.Exception.Message)"
        }
        if (Test-Path -LiteralPath $mcpExe) {
            Remove-Item -LiteralPath $new -ErrorAction SilentlyContinue
            throw 'This release does not include notes-mcp.exe, but it is already installed. Use a release that includes both executables.'
        }
    }
}
Stop-RunningNotes
if ($hasMcp) {
    try {
        Move-Item -LiteralPath $newMcp -Destination $mcpExe -Force
    } catch {
        Remove-Item -LiteralPath $new, $newMcp -ErrorAction SilentlyContinue
        throw "Could not install notes-mcp.exe. Close any MCP clients using it and run install.ps1 again. $($_.Exception.Message)"
    }
}
try {
    Move-Item -LiteralPath $new -Destination $exe -Force
} catch {
    Remove-Item -LiteralPath $new -ErrorAction SilentlyContinue
    throw "Could not install notes.exe. Close Notes and run install.ps1 again. $($_.Exception.Message)"
}

$shortcut = (New-Object -ComObject WScript.Shell).CreateShortcut($link)
$shortcut.TargetPath = $exe
$shortcut.WorkingDirectory = $dir
$shortcut.Description = 'Notes'
$shortcut.Hotkey = $Hotkey
$shortcut.Save()

if ($Startup) {
    if (-not (Test-Path -LiteralPath $runKey)) { New-Item -Path $runKey | Out-Null }
    New-ItemProperty -LiteralPath $runKey -Name GpuiNotes -PropertyType String -Value "`"$exe`" --minimized" -Force | Out-Null
}

Write-Host "Notes is installed. Find it in the Start menu$(if ($Hotkey) { ", or press $Hotkey" })."
if ($Startup) { Write-Host 'Notes will start minimized when Windows starts.' }
if ($hasMcp) {
    if ($McpClients -and $McpClients.Count -gt 0) {
        $mcpArgs = @('--install', ($McpClients -join ','))
        if ($McpReadOnly) { $mcpArgs += '--read-only' }
        & $mcpExe @mcpArgs
        if ($LASTEXITCODE -ne 0) {
            throw "MCP registration failed for one or more clients (exit code $LASTEXITCODE). Review the errors above."
        }
    } else {
        Write-Host "To connect AI clients via MCP, run: `"$mcpExe`" --install detected"
    }
}
