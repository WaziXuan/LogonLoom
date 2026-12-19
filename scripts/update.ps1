# Replace the installed exe in one atomic step without stopping anything.
# The running tray keeps the old version; the new window then offers "Restart tray"
# (otherwise the next logon uses the new version).
# -From takes another build, such as the published one.
param([string]$From = (Join-Path $PSScriptRoot '..\target\release\logonloom.exe'))
$ErrorActionPreference = 'Stop'
$src = (Resolve-Path $From).Path
$dir = Join-Path $env:LOCALAPPDATA 'Programs\LogonLoom'
$exe = Join-Path $dir 'logonloom.exe'
$new = Join-Path $dir 'logonloom.new.exe'
New-Item -ItemType Directory -Force $dir | Out-Null
Copy-Item $src $new -Force
if ((Get-FileHash $src).Hash -ne (Get-FileHash $new).Hash) { throw 'the copy differs from the build' }
if (Test-Path $exe) {
    $old = Join-Path $dir ('logonloom.old-{0:yyyyMMddHHmmss}.exe' -f (Get-Date))
    # ReplaceFile also works on a running exe: that process simply goes on from $old.
    [IO.File]::Replace($new, $exe, $old)
} else {
    [IO.File]::Move($new, $exe)
}
Write-Host "updated -> $exe"
# Only now that the right file is in place: drop older leftovers (one still running cannot be deleted; fine).
Get-ChildItem $dir -Filter 'logonloom.old-*.exe' | Where-Object { $_.FullName -ne $old } | Remove-Item -Force -ErrorAction SilentlyContinue
