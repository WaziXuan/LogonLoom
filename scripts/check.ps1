# Read-only health check (starts nothing): managed programs, readiness, the logon task and the tray process.
$exe = Join-Path $env:LOCALAPPDATA 'Programs\LogonLoom\logonloom.exe'
$out = Join-Path $env:TEMP 'logonloom-launch.txt'
$p = Start-Process -Wait -PassThru -NoNewWindow -FilePath $exe -ArgumentList '--check' -RedirectStandardOutput $out
Get-Content $out -Encoding UTF8
$t = Get-ScheduledTask -TaskName LogonLoom
"task: state=$($t.State) action=$($t.Actions[0].Execute) $($t.Actions[0].Arguments) runlevel=$($t.Principal.RunLevel) priority=$($t.Settings.Priority) trigger=$($t.Triggers[0].CimClass.CimClassName) delay=$($t.Triggers[0].Delay)"
Get-Process logonloom -ErrorAction SilentlyContinue | Select-Object Id, StartTime, @{n='MB';e={[math]::Round($_.WorkingSet64/1MB,1)}}, Path | Format-Table -AutoSize
# 0 = all well, 2 = something needs attention.
exit $p.ExitCode
