# Builds GitBro in release mode and installs it for the current user on Windows:
# binary, icon, Start menu shortcut and user PATH entry. Safe to re-run for updates,
# also while GitBro is running.
#
#   powershell -ExecutionPolicy Bypass -File .\install.ps1
#
# -NoPath leaves the user's PATH alone. Override the targets for a dry run, e.g.:
#   $env:BIN_DIR = "$env:TEMP\x\bin"; $env:START_MENU_DIR = "$env:TEMP\x\menu"; .\install.ps1 -NoPath
param([switch]$NoPath)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

Set-Location $PSScriptRoot

$BinDir = if ($env:BIN_DIR) { $env:BIN_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\GitBro' }
$StartMenuDir = if ($env:START_MENU_DIR) { $env:START_MENU_DIR } else { [Environment]::GetFolderPath('Programs') }

if (Get-Command cargo -ErrorAction SilentlyContinue) {
    cargo build --release
} elseif (Get-Command mise -ErrorAction SilentlyContinue) {
    mise exec -- cargo build --release
} else {
    Write-Error 'cargo was not found (neither directly nor via mise).'
}
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

New-Item -ItemType Directory -Force -Path $BinDir, $StartMenuDir | Out-Null

# Windows refuses to overwrite or delete a running .exe, but it may be renamed. So the new
# binary is copied next to the target, the old one moved aside, and the new one put in place.
# The moved-aside copy is removed on the next run once it is no longer running.
$exe = Join-Path $BinDir 'gitbro.exe'
$new = Join-Path $BinDir 'gitbro.new.exe'
Get-ChildItem -Path $BinDir -Filter 'gitbro.old*.exe' -ErrorAction SilentlyContinue |
    ForEach-Object { try { Remove-Item -LiteralPath $_.FullName -Force } catch {} }
Copy-Item -LiteralPath 'target\release\gitbro.exe' -Destination $new -Force
if (Test-Path -LiteralPath $exe) {
    $old = Join-Path $BinDir ('gitbro.old-{0}.exe' -f [DateTime]::Now.Ticks)
    Move-Item -LiteralPath $exe -Destination $old
    try { Remove-Item -LiteralPath $old -Force } catch {}
}
Move-Item -LiteralPath $new -Destination $exe

# Pack the PNG icons into one .ico for the shortcut. An ICO entry may hold a PNG as is;
# its size fields are one byte each, with 0 standing for 256, so 512 does not fit.
$sizes = 16, 24, 32, 48, 64, 128, 256
$images = foreach ($size in $sizes) { , [IO.File]::ReadAllBytes((Join-Path $PSScriptRoot "assets\gitbro-$size.png")) }
$icon = Join-Path $BinDir 'gitbro.ico'
$stream = New-Object IO.MemoryStream
$writer = New-Object IO.BinaryWriter($stream)
$writer.Write([UInt16]0)              # reserved
$writer.Write([UInt16]1)              # type: icon
$writer.Write([UInt16]$sizes.Count)
$offset = 6 + 16 * $sizes.Count
for ($i = 0; $i -lt $sizes.Count; $i++) {
    $dim = if ($sizes[$i] -ge 256) { 0 } else { $sizes[$i] }
    $writer.Write([Byte]$dim)         # width
    $writer.Write([Byte]$dim)         # height
    $writer.Write([Byte]0)            # palette size
    $writer.Write([Byte]0)            # reserved
    $writer.Write([UInt16]1)          # colour planes
    $writer.Write([UInt16]32)         # bits per pixel
    $writer.Write([UInt32]$images[$i].Length)
    $writer.Write([UInt32]$offset)
    $offset += $images[$i].Length
}
foreach ($image in $images) { $writer.Write($image) }
$writer.Flush()
[IO.File]::WriteAllBytes($icon, $stream.ToArray())
$writer.Dispose()

# Start menu entry; Windows search finds it there as well.
$shortcut = Join-Path $StartMenuDir 'GitBro.lnk'
$shell = New-Object -ComObject WScript.Shell
$link = $shell.CreateShortcut($shortcut)
$link.TargetPath = $exe
$link.WorkingDirectory = $env:USERPROFILE
$link.IconLocation = "$icon,0"
$link.Description = 'Slim Git client'
$link.Save()

# Put the binary on the user's PATH so `gitbro [path-to-repo]` works in new terminals.
# Read and written through the registry: [Environment]::SetEnvironmentVariable would expand
# entries such as %USERPROFILE%\bin for good.
$envKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
$userPath = [string]$envKey.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
$entries = @($userPath.Split(';') | Where-Object { $_ })
$expanded = @($entries | ForEach-Object { [Environment]::ExpandEnvironmentVariables($_).TrimEnd('\') })
if ($expanded -contains $BinDir.TrimEnd('\')) {
    # Already there.
} elseif ($NoPath) {
    $pathNote = "$BinDir is not in your PATH."
} else {
    $envKey.SetValue('Path', (($entries + $BinDir) -join ';'), 'ExpandString')
    # Deleting a variable that doesn't exist still tells Explorer to reload the environment,
    # so terminals started from it see the new PATH.
    [Environment]::SetEnvironmentVariable('GITBRO_INSTALL_REFRESH', $null, 'User')
    $pathNote = "Added $BinDir to your PATH; open a new terminal to use it."
}
$envKey.Close()

Write-Host 'GitBro installed:'
Write-Host "  Binary    $exe"
Write-Host "  Shortcut  $shortcut"
if (Test-Path variable:pathNote) { Write-Host "Note: $pathNote" }
