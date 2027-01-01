//! The resident part: a tray icon on a hidden Win32 window. No GUI framework is loaded here;
//! the management window is a separate `--ui` process started on demand.

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::core::{self, paths, t, AppConfig};
use crate::orchestrate::{self, Coordinator, ManagedConfig, NetChecker, SilentLauncher};
use crate::{changes, watch};

const WM_TRAY: u32 = WM_APP + 1;
const WM_BALLOON: u32 = WM_APP + 2;
const WM_TIP: u32 = WM_APP + 3;
const ID_OPEN: usize = 1;
const ID_LAUNCH: usize = 2;
const ID_RESCAN: usize = 3;
const ID_LAST: usize = 4;
const ID_UPDATE: usize = 5;
const ID_EXIT: usize = 9;

static HWND_RAW: AtomicIsize = AtomicIsize::new(0);
/// Notices waiting to be shown: title, text, what a click on it opens.
static NOTES: Mutex<std::collections::VecDeque<(String, String, usize)>> = Mutex::new(std::collections::VecDeque::new());
/// How long one notice stays before the next takes its place.
const NOTE_TIME: Duration = Duration::from_secs(8);
static NOTE_AT: Mutex<Option<Instant>> = Mutex::new(None);
static TIP: Mutex<String> = Mutex::new(String::new());
static TASKBAR_CREATED: AtomicIsize = AtomicIsize::new(0);

fn hwnd() -> HWND {
    HWND(HWND_RAW.load(Ordering::SeqCst) as _)
}

/// Runs in progress: leaving the tray waits for them, so no program is left out.
static RUNS: Mutex<Vec<std::thread::JoinHandle<()>>> = Mutex::new(vec![]);
static LIMITS_STOP: Mutex<Option<Arc<crate::limits::SyncEvent>>> = Mutex::new(None);
const COPY_NOTE: usize = 0x4C4C_0001;

/// Title of the hidden tray window; names the build so a newer window can tell an old tray.
/// Not "LogonLoom": the window process looks its own window up by that title.
fn tray_title() -> String {
    format!("LogonLoom tray {}", core::build_id())
}

/// The running tray of this session: (window, is it the same build as this process?).
pub fn find_tray() -> Option<(HWND, bool)> {
    tray_window().map(|(h, title)| (h, title == tray_title()))
}

/// Does a tray run whose build is not the one on disk?
pub fn is_outdated() -> bool {
    tray_window().is_some_and(|(_, title)| !title.ends_with(&core::disk_build_id()))
}

fn tray_window() -> Option<(HWND, String)> {
    let class = core::wide(&core::own_name("LogonLoomTray"));
    unsafe {
        let h = FindWindowW(PCWSTR(class.as_ptr()), PCWSTR::null()).ok()?;
        let mut buf = [0u16; 128];
        let _ = GetWindowTextW(h, &mut buf);
        Some((h, core::from_wide(&buf)))
    }
}

fn tray_lock_held() -> bool {
    lock_held("Tray")
}

/// Does a LogonLoom process of this session hold this lock for as long as it lives?
fn lock_held(name: &str) -> bool {
    use windows::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
    let name = core::wide(&core::own_name(&format!("Local\\LogonLoom.{name}")));
    match unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(name.as_ptr())) } {
        Ok(h) => {
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(h) };
            true
        }
        Err(_) => false,
    }
}

/// For the window, on the user's click: ask the tray to leave (it finishes a run first) and start the build on disk,
/// which may be newer than the window asking.
pub fn restart_tray() -> Result<(), String> {
    let mut before = None;
    if let Some((h, _)) = find_tray() {
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
        before = crate::update::own_file(pid);
        unsafe { PostMessageW(Some(h), WM_COMMAND, WPARAM(ID_EXIT), LPARAM(0)) }.map_err(|e| e.to_string())?;
        let until = Instant::now() + Duration::from_secs(180);
        // Its lock, not its window: the window goes first while a run may still be finishing.
        while tray_lock_held() {
            if Instant::now() > until {
                return Err(t("正在启动应用，暂时无法重启后台程序。请稍后重试。", "Apps are still starting, so the background app can't restart yet. Try again later.").into());
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    if start_tray() {
        return Ok(());
    }
    // The version the window runs did work: better that one than none at the next sign-in.
    match crate::update::back_to_own(before) {
        Ok(true) if start_tray() => return Err(t("新版本无法启动，已恢复到之前的版本。", "The new version couldn't start, so the previous version was restored.").into()),
        Ok(_) => {}
        Err(e) => core::log(format!("update: cannot go back: {e}")),
    }
    Err(t("无法重启后台程序。请从“开始”菜单打开 LogonLoom。", "Couldn't restart the background app. Open LogonLoom from the Start menu.").into())
}

/// Set when this tray leaves for a version that was installed without asking.
static HAND_OFF: Mutex<Option<crate::update::Swapped>> = Mutex::new(None);

/// No window is open and no program is being started: a restart goes unnoticed.
fn idle() -> bool {
    !lock_held("UI") && !lock_held("Runner") && !running() && core::NamedLock::acquire("AutostartRun", Duration::from_millis(0)).is_ok()
}

/// The last thing this tray does: start the new version and see it stand, or go back to the old one.
fn hand_off(u: crate::update::Swapped) {
    if start_tray() {
        return core::log(format!("update: {} runs", u.version));
    }
    core::log(format!("update: {} did not start; going back to {}", u.version, crate::VERSION));
    match crate::update::roll_back(&u) {
        Ok(()) if start_tray() => {}
        Ok(()) => core::log("update: the earlier version did not start either"),
        Err(e) => core::log(format!("update: cannot go back: {e}")),
    }
}

/// Start the tray of the build on disk; true once it has been up for a few seconds.
fn start_tray() -> bool {
    use std::os::windows::process::CommandExt;
    let mut c = match std::process::Command::new(paths::exe()).arg("--tray").creation_flags(0x0800_0000).spawn() {
        Ok(c) => c,
        Err(e) => {
            core::log(format!("cannot start the tray: {e}"));
            return false;
        }
    };
    let up = || find_tray().is_some() && !is_outdated();
    let until = Instant::now() + Duration::from_secs(30);
    while Instant::now() < until {
        if up() {
            std::thread::sleep(Duration::from_secs(3));
            if up() {
                return true;
            }
        }
        // It leaves at once when another tray (the user's, the logon task's) came first: then that one counts.
        if !matches!(c.try_wait(), Ok(None)) && !tray_lock_held() {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = c.kill();
    let _ = c.wait();
    false
}

/// Let the tray of this session show the message (a logon run done by a second process has no tray icon).
fn hand_over(title: &str, text: &str, go: usize) -> bool {
    use windows::Win32::System::DataExchange::COPYDATASTRUCT;
    let w: Vec<u16> = format!("{title}\0{text}\0{go}").encode_utf16().collect();
    let cd = COPYDATASTRUCT { dwData: COPY_NOTE, cbData: (w.len() * 2) as u32, lpData: w.as_ptr() as *mut _ };
    for _ in 0..20 {
        if let Some((h, _)) = find_tray() {
            let mut res = 0usize;
            unsafe { SendMessageTimeoutW(h, WM_COPYDATA, WPARAM(0), LPARAM(&cd as *const _ as isize), SMTO_ABORTIFHUNG, 3000, Some(&mut res)) };
            return res == 1;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    false
}

/// Show a balloon notification from any thread.
pub fn notify(title: &str, text: &str) {
    notify_at(title, text, 0);
}

/// `go`: what a click on it shows, a place in the window (`ui::GO_…`); 0 = just the window.
fn notify_at(title: &str, text: &str, go: usize) {
    if HWND_RAW.load(Ordering::SeqCst) == 0 {
        if !hand_over(title, text, go) {
            // No tray that can show it: a plain message box is better than silence.
            let (a, b) = (core::wide(title), core::wide(text));
            unsafe { MessageBoxW(None, PCWSTR(b.as_ptr()), PCWSTR(a.as_ptr()), MB_OK | MB_ICONWARNING | MB_SETFOREGROUND) };
        }
        return;
    }
    NOTES.lock().unwrap().push_back((title.to_string(), text.to_string(), go));
    unsafe {
        let _ = PostMessageW(Some(hwnd()), WM_BALLOON, WPARAM(0), LPARAM(0));
    }
}

fn set_tip(s: String) {
    if HWND_RAW.load(Ordering::SeqCst) == 0 {
        return;
    }
    *TIP.lock().unwrap() = s;
    unsafe {
        let _ = PostMessageW(Some(hwnd()), WM_TIP, WPARAM(0), LPARAM(0));
    }
}

pub fn spawn_ui() {
    open_window(0);
}

/// What clicking the notification on screen shows.
static NOTE_GO: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn open_window(go: usize) {
    use std::os::windows::process::CommandExt;
    // An open window comes to the front at once, without starting a process.
    if crate::ui::show_existing_at(go) {
        return;
    }
    let mut c = std::process::Command::new(paths::exe());
    c.arg("--ui");
    match go {
        crate::ui::GO_TIMELINE => _ = c.arg("--tab=timeline"),
        crate::ui::GO_UPDATE => _ = c.arg("--tab=update"),
        crate::ui::GO_SCRIPTS => _ = c.arg("--tab=scripts"),
        _ => {}
    }
    if let Err(e) = c.creation_flags(0x0800_0000).spawn() {
        core::log(format!("cannot open the window: {e}"));
        notify(t("无法打开 LogonLoom", "Couldn't open LogonLoom"), &e.to_string());
    }
}


pub fn run(autostart: bool) -> i32 {
    let started = Instant::now();
    let lock = unsafe {
        let name = core::wide(&core::own_name("Local\\LogonLoom.Tray"));
        let m = match CreateMutexW(None, true, PCWSTR(name.as_ptr())) {
            Ok(m) => m,
            Err(e) => {
                core::log(format!("tray mutex failed: {e}"));
                if autostart {
                    // Better a run without a tray than no run at all.
                    autostart_run();
                }
                return 1;
            }
        };
        if GetLastError() == ERROR_ALREADY_EXISTS {
            // Or a restarted tray would take this process for the tray.
            let _ = windows::Win32::Foundation::CloseHandle(m);
            if autostart {
                // A tray opened earlier does not replace the logon run: do it here, then leave.
                // (Handing it over could get lost while that tray is still starting.)
                core::log("autostart: a tray already runs; doing the logon run here");
                autostart_run();
            } else if std::env::args().len() <= 1 {
                // The user opened LogonLoom. (`--tray` is a restart that came second: nothing to show.)
                spawn_ui();
            }
            return 0;
        }
        // HANDLE has no Drop: the mutex lives as long as the process, or until it hands over to a new version.
        m
    };
    core::log(format!("tray start (autostart={autostart})"));
    for n in changes::recover_pending(chrono::Duration::minutes(3)) {
        core::log(format!("recovered: {n}"));
    }
    let recovered = crate::takeover::recover();
    if let Err(e) = create_window() {
        core::log(format!("tray window failed: {e}"));
        if autostart {
            autostart_run();
        }
        return 1;
    }
    if !recovered.is_empty() {
        notify(t("已完成之前中断的更改", "Finished an interrupted change"), &recovered.join("\n"));
    }
    crate::limits::set_job_owner_active(true);
    // Create stop + named wake/burst events synchronously BEFORE spawning `limits_daemon` or
    // `autostart_run`, preventing any startup race where `autostart_run` fires `LimitsBurst` early.
    let limits_handle = match (
        crate::limits::SyncEvent::create_unnamed(true),
        crate::limits::SyncEvent::create_named("LimitsWake", false),
        crate::limits::SyncEvent::create_named("LimitsBurst", false),
    ) {
        (Ok(stop), Ok(wake), Ok(burst)) => {
            let stop_ev = Arc::new(stop);
            *LIMITS_STOP.lock().unwrap() = Some(Arc::clone(&stop_ev));
            std::thread::Builder::new()
                .name("limits-daemon".into())
                .spawn(move || limits_daemon(stop_ev, wake, burst))
                .ok()
        }
        (e1, e2, e3) => {
            core::log(format!("limits daemon: event setup failed ({:?}, {:?}, {:?})", e1.err(), e2.err(), e3.err()));
            None
        }
    };
    if autostart {
        RUNS.lock().unwrap().push(std::thread::spawn(autostart_run));
    }

    std::thread::spawn(monitor);
    std::thread::spawn(|| crate::scripts::watch(|title, text| notify_at(title, text, crate::ui::GO_SCRIPTS)));
    std::thread::spawn(|| {
        crate::update::clean_up();
        if let Some(v) = crate::update::take_quiet() {
            notify_at(&crate::tf!("LogonLoom 已更新到 {}", "LogonLoom was updated to {}", v), t("已自动安装新版本，你的设置保持不变。", "The new version was installed automatically. Your settings are unchanged."), crate::ui::GO_UPDATE);
        }
        let tell = |r: &crate::update::Release| {
            notify_at(&crate::tf!("LogonLoom {} 可用", "LogonLoom {} is available", r.version), t("选择此通知可查看新增内容并更新。", "Select this notification to see what's new and update."), crate::ui::GO_UPDATE);
        };
        crate::update::watch(tell, idle, |u| {
            *HAND_OFF.lock().unwrap() = Some(u);
            unsafe {
                let _ = PostMessageW(Some(hwnd()), WM_COMMAND, WPARAM(ID_EXIT), LPARAM(0));
            }
        });
    });
    core::log(format!("tray ready in {} ms", started.elapsed().as_millis()));
    if !autostart && std::env::args().len() <= 1 {
        spawn_ui();
    }
    unsafe {
        let mut msg = MSG::default();
        loop {
            let r = GetMessageW(&mut msg, None, 0, 0).0;
            if r == 0 {
                break;
            }
            if r == -1 {
                core::log("GetMessageW failed; tray exits");
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    let runs: Vec<_> = std::mem::take(&mut *RUNS.lock().unwrap());
    for r in runs.into_iter().filter(|r| !r.is_finished()) {
        core::log("tray leaves after the run in progress");
        let _ = r.join();
    }
    if let Some(ev) = LIMITS_STOP.lock().unwrap().take() {
        ev.signal();
    }
    if let Some(h) = limits_handle {
        let _ = h.join();
    }
    crate::limits::global_jobs().clear_all_limits();
    crate::limits::set_job_owner_active(false);
    remove_icon();
    if let Some(u) = HAND_OFF.lock().unwrap().take() {
        // The new tray must find neither this window nor this lock.
        unsafe {
            let _ = DestroyWindow(hwnd());
            let _ = windows::Win32::Foundation::CloseHandle(lock);
        }
        HWND_RAW.store(0, Ordering::SeqCst);
        hand_off(u);
    }
    0
}

/// For looking at the menu during development: shows it once, starts nothing, touches no tray.
pub fn menu_demo() -> i32 {
    if create_demo_window().is_ok() {
        show_menu(hwnd());
    }
    0
}

fn create_demo_window() -> windows::core::Result<()> {
    unsafe {
        let h = CreateWindowExW(WINDOW_EX_STYLE(0), windows::core::w!("Static"), windows::core::w!("LogonLoom menu"), WINDOW_STYLE(0), 0, 0, 0, 0, None, None, None, None)?;
        HWND_RAW.store(h.0 as isize, Ordering::SeqCst);
    }
    Ok(())
}

fn autostart_run() {
    tasks_com();
    if crate::elevate::raised() {
        core::log("autostart: started as administrator; nothing is launched");
        return notify(t("无法运行启动计划", "Couldn't run the startup plan"), raised_text());
    }
    // One logon run at a time in this session. (`idle` holds this for a moment when it looks.)
    let Ok(_running) = core::NamedLock::acquire("AutostartRun", Duration::from_secs(2)) else {
        core::log("autostart: a logon run is already in progress");
        return;
    };
    let marker = orchestrate::autostart_marker();
    if marker.as_ref().is_some_and(|m| m.exists()) {
        core::log("autostart: already completed in this logon session, skipping");
        return;
    }
    // Every logon run settles interrupted take-overs first, whichever way it was started.
    crate::takeover::recover();
    let cfg = match ManagedConfig::try_load() {
        Ok(c) => c,
        Err(e) => {
            core::log(format!("autostart: {e}"));
            notify(t("无法运行启动计划", "Couldn't run the startup plan"), &e);
            return;
        }
    };
    let unsettled = cfg.items.iter().any(|i| i.pending);
    if !cfg.items.is_empty() {
        let base = core::session::logon_time().unwrap_or_else(chrono::Local::now);
        let co = Arc::new(Coordinator::new(cfg, Arc::new(SilentLauncher), Arc::new(NetChecker), base, "logon", "autostart"));
        let s = co.run(None);
        orchestrate::persist(&s);
        report_run(&s);
    }
    // Written only after the run: a crash part-way lets a retried task run again,
    // and anything already started is then simply skipped as running.
    // Not written while a take-over is unsettled, so the next request tries again.
    if let Some(marker) = marker.filter(|_| !unsettled) {
        if let Err(e) = std::fs::write(&marker, chrono::Local::now().to_rfc3339()) {
            core::log(format!("autostart: cannot write marker {}: {e}", marker.display()));
        }
    }
}

/// Why nothing is started from a LogonLoom that runs as administrator.
pub fn raised_text() -> &'static str {
    t("LogonLoom 正以管理员身份运行，由它启动的应用也会获得管理员权限。请以普通方式打开 LogonLoom。", "LogonLoom is running as administrator, so apps it starts would be too. Open LogonLoom normally.")
}

pub fn report_run(s: &orchestrate::RunSummary) {
    let bad: Vec<String> = s.events.iter().filter(|e| e.state.is_bad()).map(|e| crate::tf!("{}：{} {}", "{}: {} {}", e.item_name, e.state.label(), e.detail)).collect();
    if !bad.is_empty() {
        notify_at(t("部分应用未能启动", "Some apps couldn't start"), &bad.join("\n"), crate::ui::GO_TIMELINE);
    }
    let done = s.last.values().filter(|x| matches!(x, orchestrate::ItemState::Started | orchestrate::ItemState::Ready | orchestrate::ItemState::AlreadyRunning)).count();
    set_tip(format!("LogonLoom — {}", crate::tf!("已启动 {} 个应用，{} 个失败", "{} apps started, {} failed", done, bad.len())));
}

fn tasks_com() {
    crate::tasks::com_init();
}

/// Watch for autostart changes: scan, reclaim, and notify new entries.
fn monitor() {
    tasks_com();
    let (tx, rx) = mpsc::channel::<()>();
    watch::start_watchers(tx);
    // First pass a little later, so logon is not slowed down.
    std::thread::sleep(Duration::from_secs(20));
    loop {
        check_once(false);
        // Wait for a change (debounced 3 s) or 15 minutes.
        match rx.recv_timeout(Duration::from_secs(15 * 60)) {
            Ok(()) => {
                std::thread::sleep(Duration::from_secs(3));
                while rx.try_recv().is_ok() {}
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(_) => std::thread::sleep(Duration::from_secs(15 * 60)),
        }
    }
}

static TOLD: Mutex<Vec<String>> = Mutex::new(vec![]);

/// `asked`: the user wants to know now, whatever the notification setting. Returns whether there was news.
pub fn check_once(asked: bool) -> bool {
    let cfg = AppConfig::load();
    core::set_english(cfg.english);
    // What a permission prompt left open.
    for n in changes::recover_pending(chrono::Duration::minutes(3)) {
        core::log(format!("recovered: {n}"));
    }
    let mut notes = crate::takeover::recover();
    let r = crate::scan_now(false);
    let mut m = ManagedConfig::load();
    notes.extend(watch::reclaim(&r, &mut m));
    let r = if notes.is_empty() { r } else { crate::scan_now(false) };
    let findings = watch::compare(&r, true);
    let (mut lasting, news): (Vec<_>, Vec<_>) = findings.into_iter().filter(|_| cfg.notify_new_entries || asked).partition(|f| f.kind == "reenabled");
    notes.extend(news.into_iter().map(|f| f.text));
    let mut lasting: Vec<String> = lasting.drain(..).map(|f| f.text).collect();
    lasting.extend(crate::takeover::self_task_problem());
    // A state that lasts is said once, not at every look; again only after it was gone.
    let told = std::mem::replace(&mut *TOLD.lock().unwrap(), lasting.clone());
    notes.extend(lasting.into_iter().filter(|p| asked || !told.contains(p)));
    let news = !notes.is_empty();
    if news {
        notes.truncate(6);
        notify(t("启动应用已更改", "Startup apps changed"), &notes.join("\n"));
    }
    news
}

/// Coalesce burst rescan deadlines (`+5s`, `+15s`, `+45s`) within a 1s window so launching many
/// limited apps during logon never drops the `+15s` or `+45s` follow-up sweeps.
fn schedule_burst_deadlines(deadlines: &mut Vec<Instant>, now: Instant) {
    const BURST_OFFSETS_SECS: [u64; 3] = [5, 15, 45];
    const COALESCE_WINDOW: Duration = Duration::from_secs(1);
    deadlines.retain(|&t| t > now);
    for secs in BURST_OFFSETS_SECS {
        let target = now + Duration::from_secs(secs);
        let near = deadlines.iter().any(|&existing| {
            existing.saturating_duration_since(target) <= COALESCE_WINDOW
                && target.saturating_duration_since(existing) <= COALESCE_WINDOW
        });
        if !near {
            deadlines.push(target);
        }
    }
    deadlines.sort();
}

/// Lightweight non-elevated background daemon for process resource limits:
/// - Zero scans / `INFINITE` kernel event wait when no enabled item has effective limits.
/// - Burst rescans at `+5s`, `+15s`, `+45s` after launching items with limits; `30s` steady-state check.
/// - Uses `PathCache` (`(pid, create_time)`) for zero-syscall steady-state path lookups.
/// - Reconciles Job Object limits via `plan_job_transition` (always clearing Job flags before restore).
/// - Silent `AccessDenied` handling (logged once per process instance; never elevates, never spams balloons).
fn limits_daemon(
    stop_ev: Arc<crate::limits::SyncEvent>,
    wake_ev: crate::limits::SyncEvent,
    burst_ev: crate::limits::SyncEvent,
) {
    use std::collections::{HashMap, HashSet};
    use windows::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::{WaitForMultipleObjects, WaitForSingleObject, INFINITE};

    const STEADY_MS: i64 = 30_000;

    let mut cache = crate::limits::PathCache::new();
    let mut prev_active: HashMap<String, (orchestrate::ManagedItem, crate::limits::EffectivePolicy)> =
        HashMap::new();
    let mut burst_deadlines: Vec<Instant> = Vec::new();
    let mut logged_denied: HashSet<(u32, i64)> = HashSet::new();
    let handles = [stop_ev.raw(), wake_ev.raw(), burst_ev.raw()];

    loop {
        let stopping = unsafe { WaitForSingleObject(stop_ev.raw(), 0) } == WAIT_OBJECT_0;
        if stopping {
            break;
        }

        let cfg = match ManagedConfig::try_load() {
            Ok(c) => c,
            Err(e) => {
                core::log(format!("limits daemon: config unreadable ({e}), retrying later"));
                let r = unsafe { WaitForMultipleObjects(&handles, false, STEADY_MS as u32) };
                if r == WAIT_OBJECT_0 {
                    break;
                }
                continue;
            }
        };

        let topo = crate::limits::topology();
        let jobs = crate::limits::global_jobs();
        let mut cur_active: HashMap<String, (&orchestrate::ManagedItem, crate::limits::EffectivePolicy)> =
            HashMap::new();
        for it in &cfg.items {
            if it.enabled && !it.pending {
                if let Some(ep) = it.limits.resolve(topo) {
                    cur_active.insert(it.id.clone(), (it, ep));
                }
            }
        }

        // Reconcile Job Object transitions BEFORE scanning/restoring/applying processes.
        let mut all_ids: HashSet<String> = prev_active.keys().cloned().collect();
        all_ids.extend(cur_active.keys().cloned());
        all_ids.extend(jobs.item_ids());

        let mut pending_restores: Vec<(orchestrate::ManagedItem, Vec<u32>)> = Vec::new();
        let mut pending_active_transitions: Vec<(
            Option<orchestrate::ManagedItem>,
            Option<crate::limits::EffectivePolicy>,
            Vec<u32>,
            orchestrate::ManagedItem,
            crate::limits::EffectivePolicy,
        )> = Vec::new();

        for id in &all_ids {
            let mut has_job = jobs.has_job(id);
            let prev_eff = prev_active.contains_key(id);
            let new_act = cur_active.contains_key(id);
            // If an active item toggled `include_children` to false, clear & remove its Job immediately
            // AND preserve the cleared child PIDs so they can be restored unless owned by another item.
            let mut dropped_job_pids = vec![];
            if has_job && new_act && cur_active.get(id).is_some_and(|(it, _)| !it.limits.include_children) {
                dropped_job_pids = jobs.clear_and_remove(id);
                has_job = false;
            }
            let pol_changed = match (prev_active.get(id), cur_active.get(id)) {
                (Some((_, p1)), Some((_, p2))) => p1 != p2,
                // First sight of an item that already had a Job registered (e.g. by autostart_run):
                // reconcile its Job limits unconditionally (idempotent if already matching).
                (None, Some(_)) => has_job,
                _ => false,
            };
            let plan = crate::limits::plan_job_transition(has_job, prev_eff, new_act, pol_changed);
            let cleared_pids = if plan.clear_job {
                jobs.clear_and_remove(id)
            } else {
                vec![]
            };
            if plan.update_job {
                jobs.update_limits(id, cur_active.get(id).map(|(_, ep)| ep));
            }
            if plan.restore_pids {
                if let Some((prev_item, _)) = prev_active.get(id) {
                    pending_restores.push((prev_item.clone(), cleared_pids));
                }
            }
            if new_act {
                if let Some(&(cur_item, cur_pol)) = cur_active.get(id) {
                    let prev_entry = prev_active.get(id);
                    let changed_scope_or_policy = prev_entry.is_some_and(|(pi, pp)| {
                        *pp != cur_pol
                            || pi.limits != cur_item.limits
                            || pi.running_match != cur_item.running_match
                            || pi.target != cur_item.target
                    });
                    if changed_scope_or_policy || !dropped_job_pids.is_empty() {
                        pending_active_transitions.push((
                            prev_entry.map(|(pi, _)| pi.clone()),
                            prev_entry.map(|(_, pp)| *pp),
                            dropped_job_pids,
                            cur_item.clone(),
                            cur_pol,
                        ));
                    }
                }
            }
        }

        let now = Instant::now();
        burst_deadlines.retain(|&t| t > now);
        let burst_ms = burst_deadlines
            .iter()
            .min()
            .map(|&t| (t - now).as_millis().max(1) as i64)
            .unwrap_or(-1);

        let any_effective = !cur_active.is_empty();
        let step = crate::limits::daemon_next_step(
            false,
            any_effective,
            !pending_restores.is_empty(),
            burst_ms,
            STEADY_MS,
        );
        if step.should_exit {
            break;
        }

        if step.should_scan {
            match core::procs::in_session_checked() {
                Ok(procs_list) => {
                    cache.prune(&procs_list);
                    let live_keys: HashSet<(u32, i64)> =
                        procs_list.iter().map(|p| (p.pid, p.create_time)).collect();
                    logged_denied.retain(|k| live_keys.contains(k));
                    let ct_by_pid: HashMap<u32, i64> =
                        procs_list.iter().map(|p| (p.pid, p.create_time)).collect();

                    let active_owners =
                        crate::limits::compute_active_owners(&cfg, Some(jobs), &procs_list, &mut cache);
                    let active_owned_pids: HashSet<u32> = active_owners.keys().copied().collect();

                    // Execute queued restores AFTER Job limits were cleared above, skipping any PID
                    // currently owned by another active limited item.
                    for (prev_item, extra_pids) in &pending_restores {
                        let reports = crate::limits::restore_item_processes(
                            prev_item,
                            extra_pids,
                            &active_owned_pids,
                            &procs_list,
                            &mut cache,
                        );
                        for r in reports {
                            if matches!(r.outcome, crate::limits::ApplyOutcome::AccessDenied) {
                                let key = (r.pid, ct_by_pid.get(&r.pid).copied().unwrap_or(0));
                                if logged_denied.insert(key) {
                                    core::log(format!(
                                        "limits daemon: access denied restoring {} (pid {}, {})",
                                        prev_item.name, r.pid, r.name
                                    ));
                                }
                            }
                        }
                    }

                    // Execute active-to-active scope narrowing & layer relaxation deltas
                    // right after Job limits were updated/cleared above.
                    for (prev_item, prev_pol, dropped_job_pids, cur_item, cur_pol) in
                        &pending_active_transitions
                    {
                        let (relaxed, dropped) = crate::limits::apply_item_transition_delta(
                            prev_item.as_ref(),
                            prev_pol.as_ref(),
                            dropped_job_pids,
                            cur_item,
                            cur_pol,
                            &active_owners,
                            &procs_list,
                            &mut cache,
                        );
                        for r in relaxed.into_iter().chain(dropped) {
                            if matches!(r.outcome, crate::limits::ApplyOutcome::AccessDenied) {
                                let key = (r.pid, ct_by_pid.get(&r.pid).copied().unwrap_or(0));
                                if logged_denied.insert(key) {
                                    core::log(format!(
                                        "limits daemon: access denied updating {} (pid {}, {})",
                                        cur_item.name, r.pid, r.name
                                    ));
                                }
                            }
                        }
                    }

                    // Apply limits for all currently active limited items.
                    if any_effective {
                        let reports = crate::limits::apply_config_limits_with_procs(
                            &cfg,
                            None,
                            Some(jobs),
                            &procs_list,
                            &mut cache,
                        );
                        for rep in reports {
                            for p in rep.processes {
                                if matches!(p.outcome, crate::limits::ApplyOutcome::AccessDenied) {
                                    let key = (p.pid, ct_by_pid.get(&p.pid).copied().unwrap_or(0));
                                    if logged_denied.insert(key) {
                                        core::log(format!(
                                            "limits daemon: access denied on {} (pid {}, {})",
                                            rep.name, p.pid, p.name
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    jobs.prune_empty();
                }
                Err(e) => core::log(format!("limits daemon: snapshot failed: {e}")),
            }
        } else {
            // Completely idle: release cached paths and prune empty jobs.
            cache.prune(&[]);
            logged_denied.clear();
            jobs.prune_empty();
        }

        prev_active = cur_active
            .into_iter()
            .map(|(id, (it, ep))| (id, (it.clone(), ep)))
            .collect();

        let timeout = if step.wait_infinite {
            INFINITE
        } else {
            step.wait_ms.clamp(1, u32::MAX as i64) as u32
        };

        let w = unsafe { WaitForMultipleObjects(&handles, false, timeout) };
        if w == WAIT_OBJECT_0 {
            break;
        } else if w.0 == WAIT_OBJECT_0.0 + 2 {
            // Launch burst signaled: schedule coalesced +5s, +15s, +45s follow-up sweeps.
            schedule_burst_deadlines(&mut burst_deadlines, Instant::now());
        } else if w.0 != WAIT_OBJECT_0.0 + 1 && w != WAIT_TIMEOUT {
            // Unexpected WaitForMultipleObjects failure; back off briefly before re-checking stop_ev.
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    crate::limits::global_jobs().clear_all_limits();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_deadlines_coalesce_without_dropping_15s_or_45s() {
        let t0 = Instant::now();
        let mut d = Vec::new();
        // Simulate 8 items launching 100ms apart during logon.
        for i in 0..8 {
            schedule_burst_deadlines(&mut d, t0 + Duration::from_millis(i * 100));
        }
        assert_eq!(d.len(), 3, "nearby launches must coalesce to 3 deadlines (+5s, +15s, +45s)");
        assert_eq!(d[0].duration_since(t0), Duration::from_secs(5));
        assert_eq!(d[1].duration_since(t0), Duration::from_secs(15));
        assert_eq!(d[2].duration_since(t0), Duration::from_secs(45));

        // Another launch 3s later adds its own +5s/+15s/+45s without evicting the earlier +45s!
        schedule_burst_deadlines(&mut d, t0 + Duration::from_secs(3));
        assert_eq!(d.len(), 6);
        assert!(d.contains(&(t0 + Duration::from_secs(45))));
        assert!(d.contains(&(t0 + Duration::from_secs(48))));
    }
}

// ---------------------------------------------------------------- Win32

fn create_window() -> windows::core::Result<()> {
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let class = core::wide(&core::own_name("LogonLoomTray"));
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinst.into(), lpszClassName: PCWSTR(class.as_ptr()), ..Default::default() };
        RegisterClassW(&wc);
        let title = core::wide(&tray_title());
        let h = CreateWindowExW(WINDOW_EX_STYLE(0), PCWSTR(class.as_ptr()), PCWSTR(title.as_ptr()), WINDOW_STYLE(0), 0, 0, 0, 0, None, None, Some(hinst.into()), None)?;
        HWND_RAW.store(h.0 as isize, Ordering::SeqCst);
        let tc = core::wide("TaskbarCreated");
        TASKBAR_CREATED.store(RegisterWindowMessageW(PCWSTR(tc.as_ptr())) as isize, Ordering::SeqCst);
        *TIP.lock().unwrap() = "LogonLoom".into();
        add_icon();
    }
    Ok(())
}

fn icon() -> HICON {
    // Kept: Explorer asks again whenever it restarts.
    static ONE: AtomicIsize = AtomicIsize::new(0);
    let one = ONE.load(Ordering::SeqCst);
    if one != 0 {
        return HICON(one as _);
    }
    unsafe {
        // Our icon at the exact tray size (a scaled 32 px one looks blurry), else the stock icon.
        if let Ok(h) = GetModuleHandleW(None) {
            let (w, hh) = (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON));
            if let Ok(i) = LoadImageW(Some(h.into()), PCWSTR(1 as _), IMAGE_ICON, w, hh, LR_DEFAULTCOLOR) {
                ONE.store(i.0 as isize, Ordering::SeqCst);
                return HICON(i.0);
            }
        }
        LoadIconW(None, IDI_APPLICATION).unwrap_or_default()
    }
}

fn nid() -> NOTIFYICONDATAW {
    NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd(), uID: 1, ..Default::default() }
}

fn copy_into(dst: &mut [u16], s: &str) {
    let w: Vec<u16> = s.encode_utf16().take(dst.len() - 1).collect();
    dst[..w.len()].copy_from_slice(&w);
    dst[w.len()] = 0;
}

fn add_icon() {
    let mut d = nid();
    d.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    d.uCallbackMessage = WM_TRAY;
    d.hIcon = icon();
    copy_into(&mut d.szTip, &TIP.lock().unwrap());
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &d);
    }
}

fn remove_icon() {
    let d = nid();
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &d);
    }
}

/// Windows draws classic menus light unless the process asks. The same uxtheme call that Explorer and
/// most tray apps use; exported by number only, so look it up and do without when it is missing.
fn follow_app_theme() {
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
    use windows::core::{w, PCSTR};
    static UX: std::sync::OnceLock<isize> = std::sync::OnceLock::new();
    unsafe {
        let ux = *UX.get_or_init(|| LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).map_or(0, |h| h.0 as isize));
        if ux == 0 {
            return;
        }
        let ux = windows::Win32::Foundation::HMODULE(ux as _);
        if let (Some(set), Some(flush)) = (GetProcAddress(ux, PCSTR(135 as _)), GetProcAddress(ux, PCSTR(136 as _))) {
            const ALLOW_DARK: i32 = 1;
            let set: extern "system" fn(i32) -> i32 = std::mem::transmute(set);
            let flush: extern "system" fn() = std::mem::transmute(flush);
            set(ALLOW_DARK);
            flush();
        }
    }
}

fn running() -> bool {
    RUNS.lock().unwrap().iter().any(|r| !r.is_finished())
}

/// The line under "Open": how things stand, and whether there is something to look at.
fn state_line() -> Option<(String, bool)> {
    if running() {
        return Some((t("正在启动应用…", "Starting apps…").into(), false));
    }
    // Trying an app again by hand since then counts, as it does in the window.
    let mut last = std::collections::HashMap::new();
    let mut logon = false;
    for r in orchestrate::recent_runs(20) {
        for (id, s) in r.last {
            last.entry(id).or_insert(s);
        }
        if r.base_kind == "logon" {
            logon = true;
            break;
        }
    }
    if !logon || last.is_empty() {
        return None;
    }
    let bad = last.values().filter(|s| s.is_bad()).count();
    Some(if bad > 0 { (crate::tf!("上次登录：{} 个应用需要注意", "Last sign-in: {} need attention", bad), true) } else { (t("上次登录：全部就绪", "Last sign-in: all ready").into(), false) })
}

fn show_menu(h: HWND) {
    follow_app_theme();
    // The window may have changed the language meanwhile.
    core::set_english(AppConfig::load().english);
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        let put = |id: usize, s: &str, on: bool| {
            let w = core::wide(s);
            let _ = AppendMenuW(m, if on { MF_STRING } else { MF_STRING | MF_GRAYED }, id, PCWSTR(w.as_ptr()));
        };
        let item = |id: usize, s: &str| put(id, s, true);
        item(ID_OPEN, t("打开 LogonLoom", "Open LogonLoom"));
        if let Some((s, look)) = state_line() {
            put(ID_LAST, &s, look);
        }
        if let Some(r) = crate::update::Status::load().offered() {
            item(ID_UPDATE, &crate::tf!("更新到 LogonLoom {}…", "Update to LogonLoom {}…", r.version));
        }
        // What a left click does, in bold.
        let _ = SetMenuDefaultItem(m, ID_OPEN as u32, 0);
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
        put(ID_LAUNCH, t("立即运行启动计划", "Run startup plan now"), !running() && ManagedConfig::load().items.iter().any(|i| i.enabled));
        item(ID_RESCAN, t("检查更改", "Check for changes"));
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
        item(ID_EXIT, t("退出", "Exit"));
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        let _ = SetForegroundWindow(h);
        let _ = TrackPopupMenu(m, TPM_RIGHTBUTTON, p.x, p.y, None, h, None);
        // Or the next click elsewhere would not close the menu.
        let _ = PostMessageW(Some(h), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(m);
    }
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        if msg as isize == TASKBAR_CREATED.load(Ordering::SeqCst) && msg != 0 {
            add_icon();
            return LRESULT(0);
        }
        match msg {
            WM_TRAY => {
                match (lp.0 as u32) & 0xffff {
                    // Not the double-click message too: its first click has already opened the window.
                    x if x == WM_LBUTTONUP => spawn_ui(),
                    x if x == WM_RBUTTONUP || x == WM_CONTEXTMENU => show_menu(h),
                    x if x == NIN_BALLOONUSERCLICK => open_window(NOTE_GO.load(Ordering::SeqCst)),
                    _ => {}
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                match wp.0 & 0xffff {
                    ID_OPEN => spawn_ui(),
                    ID_LAST => open_window(crate::ui::GO_TIMELINE),
                    ID_UPDATE => open_window(crate::ui::GO_UPDATE),
                    ID_LAUNCH => {
                        let h = std::thread::spawn(|| {
                            tasks_com();
                            match crate::launch_now(None, None) {
                                Ok(s) => report_run(&s),
                                Err(e) => notify(t("未启动", "Not started"), &e),
                            }
                        });
                        let mut runs = RUNS.lock().unwrap();
                        runs.retain(|r| !r.is_finished());
                        runs.push(h);
                    }
                    ID_RESCAN => {
                        std::thread::spawn(|| {
                            tasks_com();
                            if !check_once(true) {
                                notify(t("没有更改", "No changes"), t("启动应用自上次检查后没有更改。", "Startup apps haven't changed since the last check."));
                            }
                        });
                    }
                    ID_EXIT => {
                        if running() {
                            // It leaves when the run is over; the icon stays that long.
                            let mut d = nid();
                            d.uFlags = NIF_INFO;
                            d.dwInfoFlags = NIIF_INFO;
                            copy_into(&mut d.szInfoTitle, t("正在完成启动", "Finishing up"));
                            copy_into(&mut d.szInfo, t("启动完成后，LogonLoom 将退出。", "LogonLoom exits when all apps have started."));
                            let _ = Shell_NotifyIconW(NIM_MODIFY, &d);
                        }
                        PostQuitMessage(0);
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_COPYDATA => {
                use windows::Win32::System::DataExchange::COPYDATASTRUCT;
                let cd = &*(lp.0 as *const COPYDATASTRUCT);
                if cd.dwData != COPY_NOTE || cd.lpData.is_null() || cd.cbData > 64 * 1024 {
                    return LRESULT(0);
                }
                let b = std::slice::from_raw_parts(cd.lpData as *const u8, cd.cbData as usize);
                let w: Vec<u16> = b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                let s = String::from_utf16_lossy(&w);
                let p: Vec<&str> = s.split('\0').collect();
                match p[..] {
                    [title, text, go] => notify_at(title, text, go.parse().unwrap_or(0)),
                    [title, text] => notify(title, text),
                    _ => notify("LogonLoom", &s),
                }
                LRESULT(1)
            }
            WM_BALLOON | WM_TIMER => {
                let _ = KillTimer(Some(h), 1);
                // The one on screen stays a moment; a second would simply push it away.
                let mut at = NOTE_AT.lock().unwrap();
                let left = at.map_or(Duration::ZERO, |t| NOTE_TIME.saturating_sub(t.elapsed()));
                let mut notes = NOTES.lock().unwrap();
                if !left.is_zero() && !notes.is_empty() {
                    SetTimer(Some(h), 1, left.as_millis() as u32 + 50, None);
                } else if let Some((title, text, go)) = notes.pop_front() {
                    *at = Some(Instant::now());
                    if !notes.is_empty() {
                        SetTimer(Some(h), 1, NOTE_TIME.as_millis() as u32 + 50, None);
                    }
                    NOTE_GO.store(go, Ordering::SeqCst);
                    let mut d = nid();
                    d.uFlags = NIF_INFO;
                    // News of an update can wait until a game or a presentation is over.
                    d.dwInfoFlags = if go == crate::ui::GO_UPDATE { NIIF_INFO | NIIF_RESPECT_QUIET_TIME } else { NIIF_INFO };
                    copy_into(&mut d.szInfoTitle, &title);
                    copy_into(&mut d.szInfo, &text);
                    let _ = Shell_NotifyIconW(NIM_MODIFY, &d);
                }
                LRESULT(0)
            }
            WM_TIP => {
                let mut d = nid();
                d.uFlags = NIF_TIP;
                copy_into(&mut d.szTip, &TIP.lock().unwrap());
                let _ = Shell_NotifyIconW(NIM_MODIFY, &d);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(h, msg, wp, lp),
        }
    }
}
