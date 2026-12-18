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
static BALLOON: Mutex<Option<(String, String)>> = Mutex::new(None);
static TIP: Mutex<String> = Mutex::new(String::new());
static TASKBAR_CREATED: AtomicIsize = AtomicIsize::new(0);

fn hwnd() -> HWND {
    HWND(HWND_RAW.load(Ordering::SeqCst) as _)
}

/// Runs in progress: leaving the tray waits for them, so no program is left out.
static RUNS: Mutex<Vec<std::thread::JoinHandle<()>>> = Mutex::new(vec![]);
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
    use std::os::windows::process::CommandExt;
    if let Some((h, _)) = find_tray() {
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
    std::process::Command::new(paths::exe()).arg("--tray").creation_flags(0x0800_0000).spawn().map(|_| ()).map_err(|e| e.to_string())?;
    // Its window appears within a moment; report success only then.
    for _ in 0..50 {
        if find_tray().is_some() && !is_outdated() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(t("无法重启后台程序。请从“开始”菜单打开 LogonLoom。", "Couldn't restart the background app. Open LogonLoom from the Start menu.").into())
}

/// Set when this tray leaves for a version that was installed without asking.
static HAND_OFF: Mutex<Option<crate::update::Swapped>> = Mutex::new(None);

/// No window is open and no program is being started: a restart goes unnoticed.
fn idle() -> bool {
    !lock_held("UI") && !running() && core::NamedLock::acquire("AutostartRun", Duration::from_millis(0)).is_ok()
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
        if !matches!(c.try_wait(), Ok(None)) {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = c.kill();
    let _ = c.wait();
    false
}

/// Let the tray of this session show the message (a logon run done by a second process has no tray icon).
fn hand_over(title: &str, text: &str) -> bool {
    use windows::Win32::System::DataExchange::COPYDATASTRUCT;
    let w: Vec<u16> = format!("{title}\0{text}").encode_utf16().collect();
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
    NOTE_GO.store(0, Ordering::SeqCst);
    if HWND_RAW.load(Ordering::SeqCst) == 0 {
        if !hand_over(title, text) {
            // No tray that can show it: a plain message box is better than silence.
            let (a, b) = (core::wide(title), core::wide(text));
            unsafe { MessageBoxW(None, PCWSTR(b.as_ptr()), PCWSTR(a.as_ptr()), MB_OK | MB_ICONWARNING | MB_SETFOREGROUND) };
        }
        return;
    }
    *BALLOON.lock().unwrap() = Some((title.to_string(), text.to_string()));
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

/// What clicking the last notification shows: a place in the window (`ui::GO_…`), 0 = just the window.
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
            if autostart {
                // A tray opened earlier does not replace the logon run: do it here, then leave.
                // (Handing it over could get lost while that tray is still starting.)
                core::log("autostart: a tray already runs; doing the logon run here");
                autostart_run();
            } else {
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
    if autostart {
        RUNS.lock().unwrap().push(std::thread::spawn(autostart_run));
    }

    std::thread::spawn(monitor);
    std::thread::spawn(|| {
        crate::update::clean_up();
        if let Some(v) = crate::update::take_quiet() {
            notify(&crate::tf!("LogonLoom 已更新到 {}", "LogonLoom was updated to {}", v), t("已自动安装新版本，你的设置保持不变。", "The new version was installed automatically. Your settings are unchanged."));
            NOTE_GO.store(crate::ui::GO_UPDATE, Ordering::SeqCst);
        }
        let tell = |r: &crate::update::Release| {
            notify(&crate::tf!("LogonLoom {} 可用", "LogonLoom {} is available", r.version), t("选择此通知可查看新增内容并更新。", "Select this notification to see what's new and update."));
            NOTE_GO.store(crate::ui::GO_UPDATE, Ordering::SeqCst);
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
    // One logon run at a time in this session.
    let Ok(_running) = core::NamedLock::acquire("AutostartRun", Duration::from_millis(0)) else {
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

pub fn report_run(s: &orchestrate::RunSummary) {
    let bad: Vec<String> = s.events.iter().filter(|e| e.state.is_bad()).map(|e| format!("{}：{} {}", e.item_name, e.state.label(), e.detail)).collect();
    if !bad.is_empty() {
        notify(t("部分应用未能启动", "Some apps couldn't start"), &bad.join("\n"));
        NOTE_GO.store(crate::ui::GO_TIMELINE, Ordering::SeqCst);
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

/// `asked`: the user wants to know now, whatever the notification setting. Returns whether there was news.
pub fn check_once(asked: bool) -> bool {
    let cfg = AppConfig::load();
    core::set_english(cfg.english);
    let r = crate::scan_now(false);
    let mut m = ManagedConfig::load();
    let mut notes = watch::reclaim(&r, &mut m);
    let r = if notes.is_empty() { r } else { crate::scan_now(false) };
    let findings = watch::compare(&r, true);
    if cfg.notify_new_entries || asked {
        notes.extend(findings.into_iter().map(|f| f.text));
    }
    if let Some(p) = crate::takeover::self_task_problem() {
        notes.push(p);
    }
    let news = !notes.is_empty();
    if news {
        notes.truncate(6);
        notify(t("启动应用已更改", "Startup apps changed"), &notes.join("\n"));
    }
    news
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
    unsafe {
        // Our icon at the exact tray size (a scaled 32 px one looks blurry), else the stock icon.
        if let Ok(h) = GetModuleHandleW(None) {
            let (w, hh) = (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON));
            if let Ok(i) = LoadImageW(Some(h.into()), PCWSTR(1 as _), IMAGE_ICON, w, hh, LR_DEFAULTCOLOR) {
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
    unsafe {
        let Ok(ux) = LoadLibraryExW(w!("uxtheme.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) else { return };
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
                let (title, text) = s.split_once('\0').unwrap_or(("LogonLoom", &s));
                notify(title, text);
                LRESULT(1)
            }
            WM_BALLOON => {
                if let Some((title, text)) = BALLOON.lock().unwrap().take() {
                    let mut d = nid();
                    d.uFlags = NIF_INFO;
                    // News of an update can wait until a game or a presentation is over.
                    d.dwInfoFlags = if NOTE_GO.load(Ordering::SeqCst) == crate::ui::GO_UPDATE { NIIF_INFO | NIIF_RESPECT_QUIET_TIME } else { NIIF_INFO };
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
