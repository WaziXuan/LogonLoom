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
const ID_EXIT: usize = 9;

static HWND_RAW: AtomicIsize = AtomicIsize::new(0);
static BALLOON: Mutex<Option<(String, String)>> = Mutex::new(None);
static TIP: Mutex<String> = Mutex::new(String::new());
static TASKBAR_CREATED: AtomicIsize = AtomicIsize::new(0);

fn hwnd() -> HWND {
    HWND(HWND_RAW.load(Ordering::SeqCst) as _)
}

/// Show a balloon notification from any thread.
pub fn notify(title: &str, text: &str) {
    *BALLOON.lock().unwrap() = Some((title.to_string(), text.to_string()));
    unsafe {
        let _ = PostMessageW(Some(hwnd()), WM_BALLOON, WPARAM(0), LPARAM(0));
    }
}

fn set_tip(s: String) {
    *TIP.lock().unwrap() = s;
    unsafe {
        let _ = PostMessageW(Some(hwnd()), WM_TIP, WPARAM(0), LPARAM(0));
    }
}

pub fn spawn_ui() {
    use std::os::windows::process::CommandExt;
    if let Err(e) = std::process::Command::new(paths::exe()).arg("--ui").creation_flags(0x0800_0000).spawn() {
        core::log(format!("cannot open the window: {e}"));
        notify(t("打不开管理窗口", "Cannot open the window"), &e.to_string());
    }
}

/// Event a second `--autostart` instance sets to make the running tray do the logon run.
fn autostart_event() -> Option<windows::Win32::Foundation::HANDLE> {
    use windows::Win32::System::Threading::CreateEventW;
    let name = core::wide("Local\\LogonLoom.AutostartRequest");
    unsafe { CreateEventW(None, false, false, PCWSTR(name.as_ptr())).ok() }
}

pub fn run(autostart: bool) -> i32 {
    let started = Instant::now();
    unsafe {
        let name = core::wide("Local\\LogonLoom.Tray");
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
                // A tray the user opened earlier must still do this logon's run.
                match autostart_event() {
                    Some(ev) => {
                        let _ = windows::Win32::System::Threading::SetEvent(ev);
                        core::log("autostart: handed to the running tray");
                    }
                    None => {
                        core::log("autostart: cannot signal the running tray, running here");
                        autostart_run();
                    }
                }
            } else {
                spawn_ui();
            }
            return 0;
        }
        // Keep the mutex handle alive for the process lifetime.
        let _keep = m; // HANDLE has no Drop: the mutex lives as long as the process.
    }
    core::log(format!("tray start (autostart={autostart})"));
    for n in changes::recover_pending() {
        core::log(format!("recovered: {n}"));
    }
    for n in crate::takeover::recover() {
        notify(t("已补完中断的接管/释放", "Finished an interrupted take-over/release"), &n);
    }
    if let Err(e) = create_window() {
        core::log(format!("tray window failed: {e}"));
        if autostart {
            autostart_run();
        }
        return 1;
    }
    if autostart {
        std::thread::spawn(autostart_run);
    }
    if let Some(ev) = autostart_event() {
        let ev = ev.0 as isize;
        std::thread::spawn(move || loop {
            use windows::Win32::System::Threading::{WaitForSingleObject, INFINITE};
            let r = unsafe { WaitForSingleObject(windows::Win32::Foundation::HANDLE(ev as *mut _), INFINITE) };
            if r != windows::Win32::Foundation::WAIT_OBJECT_0 {
                break;
            }
            autostart_run();
        });
    }
    std::thread::spawn(monitor);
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
    remove_icon();
    0
}

fn autostart_run() {
    tasks_com();
    // One logon run at a time in this session (the event and a retried task can both arrive).
    let Ok(_running) = core::NamedLock::acquire("AutostartRun", Duration::from_millis(0)) else {
        core::log("autostart: a logon run is already in progress");
        return;
    };
    let marker = orchestrate::autostart_marker();
    if marker.exists() {
        core::log("autostart: already completed in this logon session, skipping");
        return;
    }
    let cfg = match ManagedConfig::try_load() {
        Ok(c) => c,
        Err(e) => {
            core::log(format!("autostart: {e}"));
            notify(t("启动编排没有运行", "Orchestration did not run"), &e);
            return;
        }
    };
    if !cfg.items.is_empty() {
        let base = core::session::logon_time().unwrap_or_else(chrono::Local::now);
        let co = Arc::new(Coordinator::new(cfg, Arc::new(SilentLauncher), Arc::new(NetChecker), base, "logon", "autostart"));
        let s = co.run(None);
        orchestrate::persist(&s);
        report_run(&s);
    }
    // Written only after the run: a crash part-way lets a retried task run again,
    // and anything already started is then simply skipped as running.
    if let Err(e) = std::fs::write(&marker, chrono::Local::now().to_rfc3339()) {
        core::log(format!("autostart: cannot write marker {}: {e}", marker.display()));
    }
}

pub fn report_run(s: &orchestrate::RunSummary) {
    let bad: Vec<String> = s.events.iter().filter(|e| e.state.is_bad()).map(|e| format!("{}：{} {}", e.item_name, e.state.label(), e.detail)).collect();
    if !bad.is_empty() {
        notify(t("有启动项没有成功", "Some items did not start"), &bad.join("\n"));
    }
    let done = s.events.iter().filter(|e| matches!(e.state, orchestrate::ItemState::Started | orchestrate::ItemState::Ready | orchestrate::ItemState::AlreadyRunning)).count();
    set_tip(format!("LogonLoom — {}", crate::tf!("本次启动 {} 项，失败 {} 项", "{} started, {} failed", done, bad.len())));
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
        check_once();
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

pub fn check_once() {
    let cfg = AppConfig::load();
    core::set_english(cfg.english);
    let r = crate::scan_now(false);
    let mut m = ManagedConfig::load();
    let mut notes = watch::reclaim(&r, &mut m);
    let r = if notes.is_empty() { r } else { crate::scan_now(false) };
    let findings = watch::compare(&r, true);
    if cfg.notify_new_entries {
        notes.extend(findings.into_iter().map(|f| f.text));
    }
    if let Some(p) = crate::takeover::self_task_problem() {
        notes.push(p);
    }
    if !notes.is_empty() {
        notes.truncate(6);
        notify(t("自启项有变化", "Autostart changed"), &notes.join("\n"));
    }
}

// ---------------------------------------------------------------- Win32

fn create_window() -> windows::core::Result<()> {
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let class = core::wide("LogonLoomTray");
        let wc = WNDCLASSW { lpfnWndProc: Some(wndproc), hInstance: hinst.into(), lpszClassName: PCWSTR(class.as_ptr()), ..Default::default() };
        RegisterClassW(&wc);
        let title = core::wide("LogonLoom");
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
        // Resource 1 if the exe has one, else the stock application icon.
        let hinst = GetModuleHandleW(None).ok();
        if let Some(h) = hinst {
            if let Ok(i) = LoadIconW(Some(h.into()), PCWSTR(1 as _)) {
                return i;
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

fn show_menu(h: HWND) {
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        let item = |id: usize, s: &str| {
            let w = core::wide(s);
            let _ = AppendMenuW(m, MF_STRING, id, PCWSTR(w.as_ptr()));
        };
        item(ID_OPEN, t("打开 LogonLoom", "Open LogonLoom"));
        item(ID_LAUNCH, t("立即按编排启动", "Launch managed items now"));
        item(ID_RESCAN, t("立即检查变化", "Check for changes now"));
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, PCWSTR::null());
        item(ID_EXIT, t("退出托盘（不影响已启动的程序）", "Exit tray (programs keep running)"));
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        let _ = SetForegroundWindow(h);
        let _ = TrackPopupMenu(m, TPM_RIGHTBUTTON, p.x, p.y, None, h, None);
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
                    x if x == WM_LBUTTONUP || x == WM_LBUTTONDBLCLK => spawn_ui(),
                    x if x == WM_RBUTTONUP || x == WM_CONTEXTMENU => show_menu(h),
                    x if x == NIN_BALLOONUSERCLICK => spawn_ui(),
                    _ => {}
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                match wp.0 & 0xffff {
                    ID_OPEN => spawn_ui(),
                    ID_LAUNCH => {
                        std::thread::spawn(|| {
                            tasks_com();
                            match crate::launch_now(None) {
                                Ok(s) => report_run(&s),
                                Err(e) => notify(t("没有启动", "Not launched"), &e),
                            }
                        });
                    }
                    ID_RESCAN => {
                        std::thread::spawn(|| {
                            tasks_com();
                            check_once();
                        });
                    }
                    ID_EXIT => {
                        remove_icon();
                        PostQuitMessage(0);
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_BALLOON => {
                if let Some((title, text)) = BALLOON.lock().unwrap().take() {
                    let mut d = nid();
                    d.uFlags = NIF_INFO;
                    d.dwInfoFlags = NIIF_INFO;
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
