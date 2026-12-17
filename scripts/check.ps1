# Read-only health check (starts nothing): managed programs, readiness, the logon task and the tray process.
$exe = Join-Path $env:LOCALAPPDATA 'Programs\LogonLoom\logonloom.exe'
$out = Join-Path $env:TEMP 'logonloom-launch.txt'
Start-Process -Wait -NoNewWindow -FilePath $exe -ArgumentList '--check' -RedirectStandardOutput $out
Get-Content $out -Encoding UTF8
$t = Get-ScheduledTask -TaskName LogonLoom
"task: state=$($t.State) action=$($t.Actions[0].Execute) $($t.Actions[0].Arguments) runlevel=$($t.Principal.RunLevel) priority=$($t.Settings.Priority) trigger=$($t.Triggers[0].CimClass.CimClassName) delay=$($t.Triggers[0].Delay)"
Get-Process logonloom -ErrorAction SilentlyContinue | Select-Object Id, StartTime, @{n='MB';e={[math]::Round($_.WorkingSet64/1MB,1)}}, Path | Format-Table -AutoSize
$sa = Get-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\StartupFolder' -Name 'Clash Verge.lnk' -ErrorAction SilentlyContinue
"Clash Verge.lnk StartupApproved: " + (($sa.'Clash Verge.lnk' | ForEach-Object { $_.ToString('X2') }) -join ' ')
