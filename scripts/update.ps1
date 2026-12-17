# Replace the installed exe without stopping anything: a running exe can be renamed, not overwritten.
# The running tray keeps the old version until it is exited and reopened, or until the next logon.
$ErrorActionPreference = 'Stop'
$src = Join-Path $PSScriptRoot '..\target\release\logonloom.exe'
$dir = Join-Path $env:LOCALAPPDATA 'Programs\LogonLoom'
$exe = Join-Path $dir 'logonloom.exe'
# Copies left by earlier updates (one still running cannot be deleted; that is fine).
Get-ChildItem $dir -Filter 'logonloom.old-*.exe' -ErrorAction SilentlyContinue | Remove-Item -Force -ErrorAction SilentlyContinue
$new = Join-Path $dir 'logonloom.new.exe'
Copy-Item $src $new -Force
$old = Join-Path $dir ('logonloom.old-{0:yyyyMMddHHmmss}.exe' -f (Get-Date))
Rename-Item $exe $old
try { Rename-Item $new $exe } catch { Rename-Item $old $exe; throw }
if ((Get-FileHash $src).Hash -ne (Get-FileHash $exe).Hash) { throw 'installed file differs from the build' }
Write-Host "updated -> $exe"
