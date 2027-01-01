# Take the README's pictures. Every app shown is made up: the window reads its data from a
# temporary folder (`--root`), never scans this PC, and never writes a Windows setting.
# The window opens on a desktop of its own that is never shown, so it cannot appear in front of
# anything or take the focus; LogonLoom saves the pictures itself. Run with PowerShell 7.
$ErrorActionPreference = 'Stop'
$exe = (Resolve-Path (Join-Path $PSScriptRoot '..\target\release\logonloom.exe')).Path
$out = Join-Path $PSScriptRoot '..\docs\images'
$reviewOut = Join-Path $PSScriptRoot '..\docs\screenshots'
New-Item -ItemType Directory -Force $out, $reviewOut | Out-Null
Add-Type -AssemblyName System.Drawing
Add-Type @'
using System; using System.ComponentModel; using System.Runtime.InteropServices; using System.Text;
public static class Hidden {
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
  struct SI { public int cb; public string r, desktop, title; public int x, y, w, h, cw, ch, fill, flags; public short show, n; public IntPtr r2, i, o, e; }
  [StructLayout(LayoutKind.Sequential)] struct PI { public IntPtr p, t; public int pid, tid; }
  [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern IntPtr CreateDesktopW(string n, IntPtr d, IntPtr m, int f, uint a, IntPtr s);
  [DllImport("user32.dll")] static extern bool CloseDesktop(IntPtr d);
  [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)] static extern bool CreateProcessW(string a, StringBuilder c, IntPtr x, IntPtr y, bool i, uint f, IntPtr e, string d, ref SI s, out PI p);
  [DllImport("kernel32.dll")] static extern uint WaitForSingleObject(IntPtr h, uint ms);
  [DllImport("kernel32.dll")] static extern bool TerminateProcess(IntPtr h, uint c);
  [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr h);
  // Below-normal priority; only the process started here is ever stopped.
  public static bool Run(string cmd, uint ms) {
    IntPtr d = CreateDesktopW("LogonLoomShots", IntPtr.Zero, IntPtr.Zero, 0, 0x10000000, IntPtr.Zero);
    if (d == IntPtr.Zero) throw new Win32Exception();
    try {
      var s = new SI(); s.cb = Marshal.SizeOf(s); s.desktop = "WinSta0\\LogonLoomShots"; PI p;
      if (!CreateProcessW(null, new StringBuilder(cmd), IntPtr.Zero, IntPtr.Zero, false, 0x4000, IntPtr.Zero, null, ref s, out p)) throw new Win32Exception();
      bool done = WaitForSingleObject(p.p, ms) == 0;
      if (!done) { TerminateProcess(p.p, 1); WaitForSingleObject(p.p, 3000); }
      CloseHandle(p.t); CloseHandle(p.p); return done;
    } finally { CloseDesktop(d); }
  }
}
'@

function New-DemoRoot([bool]$En) {
    $root = Join-Path ([IO.Path]::GetTempPath()) ('LogonLoom-demo-' + $(if ($En) { 'en' } else { 'zh' }))
    if (Test-Path $root) { Remove-Item $root -Recurse -Force }
    New-Item -ItemType Directory -Force "$root\sessions", "$root\history" | Out-Null
    function L($zh, $enText) { if ($En) { $enText } else { $zh } }
    function Save($o, $name) { $o | ConvertTo-Json -Depth 12 | Set-Content (Join-Path $root $name) -Encoding utf8NoBOM }
    Save ([ordered]@{ schema_version = 1; english = $En; notify_new_entries = $true }) 'config.json'

    $reg = L '注册表' 'Registry'; $regAll = L '注册表（所有用户）' 'Registry (all users)'
    $folder = L '启动文件夹' 'Startup folder'; $task = L '计划任务' 'Scheduled task'; $svc = L '服务' 'Service'
    function Entry($name, $kind, $label, $pub, [switch]$Off, [switch]$Admin, [switch]$Mine, [switch]$Managed, $health = 'Ok', $note = '') {
        $path = "C:\Program Files\$name\$($name -replace ' ').exe"
        $location = switch ($kind) { 'Task' { "\$name" } 'Service' { "HKLM\SYSTEM\CurrentControlSet\Services\$($name -replace ' ')" } 'StartupFolder' { "$name.lnk" } default { "$(if ($Admin) { 'HKLM' } else { 'HKCU' })\Software\Microsoft\Windows\CurrentVersion\Run" } }
        [ordered]@{
            id = $(if ($kind -eq 'Task') { "task:\$($name.ToLower())" } else { "demo:$($name.ToLower())" }); kind = $kind; machine = [bool]$Admin; location = $location; value_name = $name; name = $name
            raw_command = "`"$path`""; exe = $path; args = ''; work_dir = ''; state = $(if ($Off) { 'Disabled' } else { 'Enabled' })
            file = $(if ($health -eq 'Error') { 'Missing' } else { 'Present' }); publisher = $pub; signature = ''; tier = $(if ($Mine) { 'Mine' } else { 'ThirdParty' })
            health = $health; health_note = $note; can_toggle = $true; toggle_block = ''; can_take_over = $kind -ne 'Service'; take_block = $(if ($kind -eq 'Service') { L '服务由 Windows 在后台启动，与登录无关。' 'Windows starts services in the background, independent of sign-in.' } else { '' }); approved = $null; managed = [bool]$Managed
            source_label = $label; extra = ''; fingerprint = $path.ToLower(); ambiguous_path = $false; elevated = $false; needs_admin = [bool]$Admin
        }
    }
    function App($name, [switch]$Running) {
        $path = "C:\Program Files\$name\$($name -replace ' ').exe"
        [ordered]@{ name = $name; target = [ordered]@{ kind = 'Exe'; path = $path; args = ''; work_dir = ''; ps_bypass = $false; use_pwsh = $false }; exe = $path; key = $path.ToLower(); running = [bool]$Running; icon = '' }
    }
    Save @((App 'Proxy Client' -Running), (App 'Notes' -Running), (App 'Team Chat' -Running), (App 'Calendar'), (App 'Code Editor'), (App 'Mail'), (App 'Music'), (App 'Paint Studio'), (App 'Photo Album'), (App 'Reader'), (App 'Screen Recorder'), (App 'Spreadsheet'), (App 'Video Player')) 'demo-apps.json'
    $entries = @(
        (Entry 'Proxy Client' StartupFolder $folder 'Contoso' -Off -Mine -Managed)
        (Entry 'Remote Agent' Task $task 'Contoso' -Mine -Managed)
        (Entry 'Backup Script' Task $task '' -Mine)
        (Entry 'Chat' Run $reg 'Fabrikam, Inc.' -Off -Managed)
        (Entry 'Cloud Drive' Run $reg 'Northwind Traders')
        (Entry 'Game Launcher' Run $reg 'Adventure Works' -Off)
        (Entry 'Headset Control' Run $regAll 'Proseware, Inc.' -Admin)
        (Entry 'Music Player' Run $reg 'Wide World Importers' -Off)
        (Entry 'Old Printer Monitor' Run $regAll 'Litware, Inc.' -Admin -health Error -note (L '找不到文件' 'File not found'))
        (Entry 'PDF Updater' Service $svc 'Tailspin Toys' -Admin)
        (Entry 'Screen Capture' Run $reg 'Fabrikam, Inc.')
        (Entry 'Update Helper' Task $task 'Litware, Inc.' -Admin)
    )
    Save ([ordered]@{ entries = $entries; errors = @(); took_ms = 0 }) 'demo-scan.json'

    function Tcp($port) { [ordered]@{ kind = 'Tcp'; process = ''; host = '127.0.0.1'; port = $port; url = ''; proxy = ''; expect = @(); consecutive = 1 } }
    function Item($id, $name, $group, $order, $deps, $ready, $delay = 0) {
        [ordered]@{ id = $id; name = $name; enabled = $true; group = $group; order = $order; delay_seconds = $delay
            target = [ordered]@{ kind = 'Exe'; path = "C:\Program Files\$name\$($name -replace ' ').exe"; args = ''; work_dir = ''; ps_bypass = $false; use_pwsh = $false }
            skip_if_running = $true; running_match = ''; depends_on = @($deps); wait_for = @(); ready_when = @($ready); timeout_seconds = 60; auto_reclaim = $false; notes = '' }
    }
    Save ([ordered]@{ schema_version = 1; group_delays = [ordered]@{ High = 0; Medium = 0; Low = 0; Delayed = 30 }; max_concurrency = 4; items = @(
            (Item a 'Proxy Client' High 0 @() @(Tcp 8080))
            (Item b 'Remote Agent' Medium 0 @('a') @())
            (Item c 'Chat' Medium 1 @('a') @())
            (Item d 'Cloud Drive' Low 0 @() @() 5)) | ForEach-Object {
                $from = $entries | Where-Object name -eq $_.name | Where-Object managed
                if ($from.kind -eq 'Task') { $_.target.kind = 'Task'; $_.target.path = $from.location; $_.target.args = '' }
                elseif ($from) { $_.origin = [ordered]@{ entry_id = $from.id; source = $from.source_label; location = $from.location; value_name = $from.value_name; take_over_op = ''; original = @{}; disabled = @{} } }
                if ($_.id -eq 'd') {
                    $_.limits = [ordered]@{ preset = 'BackgroundSaver'; include_children = $true; include_install_dir = $true }
                }
                $_
            } }) 'managed.json'

    Save ([ordered]@{
        system_mask = 65535; logical_cpus = 16; processor_groups = 1; is_hybrid = $true
        e_cores_mask = 65280; single_core_mask = 32768
        cores = @(
            [ordered]@{ mask = 3; efficiency_class = 1 }
            [ordered]@{ mask = 12; efficiency_class = 1 }
            [ordered]@{ mask = 48; efficiency_class = 1 }
            [ordered]@{ mask = 192; efficiency_class = 1 }
            [ordered]@{ mask = 768; efficiency_class = 0 }
            [ordered]@{ mask = 3072; efficiency_class = 0 }
            [ordered]@{ mask = 12288; efficiency_class = 0 }
            [ordered]@{ mask = 49152; efficiency_class = 0 }
        )
    }) 'demo-topology.json'

    Save ([ordered]@{
        main_and_children = @(
            [ordered]@{ pid = 6012; create_time = 1000; name = 'CloudDrive.exe'; path = 'C:\Program Files\Cloud Drive\CloudDrive.exe'; rel_path = $null; depth = 0 }
            [ordered]@{ pid = 6188; create_time = 1010; name = 'CloudDrive.Helper.exe'; path = 'C:\Program Files\Cloud Drive\CloudDrive.Helper.exe'; rel_path = $null; depth = 1 }
            [ordered]@{ pid = 6240; create_time = 1020; name = 'CloudDrive.Indexer.exe'; path = 'C:\Program Files\Cloud Drive\CloudDrive.Indexer.exe'; rel_path = $null; depth = 2 }
        )
        install_dir = 'C:\Program Files\Cloud Drive'
        install_dir_unsafe = $null
        install_dir_companions = @(
            [ordered]@{ pid = 6312; create_time = 1030; name = 'CloudSync.Service.exe'; path = 'C:\Program Files\Cloud Drive\26.218.1108.0006\CloudSync.Service.exe'; rel_path = '26.218.1108.0006\CloudSync.Service.exe'; depth = 0 }
            [ordered]@{ pid = 6404; create_time = 1040; name = 'FileCoAuth.exe'; path = 'C:\Program Files\Cloud Drive\26.218.1108.0006\FileCoAuth.exe'; rel_path = '26.218.1108.0006\FileCoAuth.exe'; depth = 0 }
        )
        newly_appeared_other = @(
            [ordered]@{ pid = 7120; create_time = 1050; name = 'NotesSync.exe'; path = 'C:\Program Files\Notes\NotesSync.exe'; rel_path = $null; depth = 0 }
        )
    }) 'demo-related.json'

    function Script($id, $name, $task, $log = '', $age = 0, [switch]$Resident) { [ordered]@{ id = $id; name = $name; task = $task; file = ''; log = $log; words = 'error, failed'; max_age_minutes = $age; resident = [bool]$Resident; notify = $true } }
    Save ([ordered]@{ schema_version = 1; scripts = @(
            (Script s1 (L '笔记同步' 'Notes sync') '\Notes Sync' 'C:\Scripts\notes-sync.log' 60)
            (Script s2 (L '照片备份' 'Photo backup') '\Backup Script' 'C:\Scripts\backup.log' 4320)
            (Script s3 (L '窗口布局助手' 'Window layout helper') '\Window Layout' -Resident)
            (Script s4 (L '下载文件夹整理' 'Downloads tidy-up') '\Tidy Downloads' '' 4320)) }) 'scripts.json'
    function Report($state, $detail, $when, $ok) { [ordered]@{ state = $state; detail = $detail; when = $when; last_ok = $(if ($ok) { $ok.ToString('o') } else { $null }); file = 'C:\Scripts\x.ps1'; running = $state -eq 'Up' } }
    $noon = (Get-Date).Date
    Save ([ordered]@{
            s1 = Report Ok '' (L '登录时、每 5 分钟' 'at sign-in, every 5 min') $noon.AddHours(0.4)
            s2 = Report Ok '' (L '每天' 'daily') $noon.AddHours(-2.5)
            s3 = Report Up '' (L '登录时' 'at sign-in') $null
            s4 = Report Gone (L '找不到文件：C:\Scripts\tidy-downloads.ps1' 'File not found: C:\Scripts\tidy-downloads.ps1') (L '每天' 'daily') $noon.AddHours(-26) }) 'demo-reports.json'

    $base = (Get-Date).Date.AddHours(8); $run = $base.ToString('yyyyMMdd-HHmmss') + '-demo'
    function Ev($id, $name, $at, $state, $detail = '', $id2 = $null) { [ordered]@{ run_id = $run; item_id = $id; item_name = $name; at = $base.AddSeconds($at).ToString('o'); offset = $at; state = $state; detail = $detail; pid = $id2 } }
    $events = @(
        (Ev a 'Proxy Client' 0.9 Launching), (Ev a 'Proxy Client' 1.2 Started 'exe' 4120), (Ev a 'Proxy Client' 1.2 WaitingReady 'tcp 127.0.0.1:8080'), (Ev a 'Proxy Client' 3.4 Ready)
        (Ev b 'Remote Agent' 0.9 WaitingDependency 'Proxy Client'), (Ev b 'Remote Agent' 3.4 Launching), (Ev b 'Remote Agent' 3.9 Started 'exe' 5236)
        (Ev c 'Chat' 0.9 WaitingDependency 'Proxy Client'), (Ev c 'Chat' 3.4 Launching), (Ev c 'Chat' 4.1 Started 'exe' 5544)
        (Ev d 'Cloud Drive' 0.9 WaitingDelay '5 s'), (Ev d 'Cloud Drive' 5.0 Launching), (Ev d 'Cloud Drive' 5.5 Started 'exe' 6012))
    Save ([ordered]@{ run_id = $run; session_id = 1; logon_at = $base.ToString('o'); base_at = $base.ToString('o'); base_kind = 'logon'; manager_started_at = $base.AddSeconds(0.8).ToString('o')
            finished_at = $base.AddSeconds(5.5).ToString('o'); trigger = 'autostart'; events = $events; last = [ordered]@{ a = 'Ready'; b = 'Started'; c = 'Started'; d = 'Started' } }) "sessions\$run.json"
    $root
}

function Save-Window([string]$Root, [string]$Tab, [string]$Theme, [string]$File, [string]$DestDir = $out, [string[]]$Steps = @()) {
    $play = Join-Path $Root 'play.txt'; $pic = Join-Path $Root 'pic.png'
    $lines = @('wait 900') + $Steps + @("shot $pic", 'wait 400')
    $lines -join "`n" | Set-Content $play
    $ok = [Hidden]::Run("`"$exe`" --ui `"--play=$play`" `"--root=$Root`" --theme=$Theme --tab=$Tab --size=1080x680", 15000)
    if (-not (Test-Path $pic)) { throw "${File}: no picture (finished: $ok)" }
    # Saved again: the program writes its PNG files uncompressed.
    $b = [Drawing.Bitmap]::new($pic); $b.Save((Join-Path $DestDir $File), [Drawing.Imaging.ImageFormat]::Png); $b.Dispose()
    Remove-Item $pic
    Write-Host "saved $(Join-Path $DestDir $File)"
}

foreach ($lang in 'en', 'zh') {
    $root = New-DemoRoot ($lang -eq 'en')
    Save-Window $root inventory light "apps-$lang.png"
    Save-Window $root managed light "plan-$lang.png"
    Save-Window $root timeline dark "timeline-$lang.png"
    Save-Window $root scripts light "scripts-$lang.png"

    # Local review screenshots (gitignored docs/screenshots/) for v0.7.0 resource limits UI.
    Save-Window $root managed light "editor-bg-$lang.png" $reviewOut @('edit d', 'wait 250', 'scroll_end', 'wait 350')
    Save-Window $root managed light "editor-custom-$lang.png" $reviewOut @('edit d', 'wait 200', 'preset custom', 'prio idle', 'eco 1', 'io very_low', 'affinity mask:0xf000', 'wait 200', 'scroll_end', 'wait 350')
    Save-Window $root managed light "detect-$lang.png" $reviewOut @('edit d', 'wait 200', 'detect', 'wait 350')
    if ($lang -eq 'zh') {
        Save-Window $root managed dark "editor-bg-dark-$lang.png" $reviewOut @('edit d', 'wait 250', 'scroll_end', 'wait 350')
        Save-Window $root managed dark "editor-custom-dark-$lang.png" $reviewOut @('edit d', 'wait 200', 'preset custom', 'prio idle', 'eco 1', 'io very_low', 'affinity mask:0xf000', 'wait 200', 'scroll_end', 'wait 350')
        Save-Window $root managed dark "detect-dark-$lang.png" $reviewOut @('edit d', 'wait 200', 'detect', 'wait 350')
    }
    Remove-Item $root -Recurse -Force
}
