//! One change with administrator rights, after Windows has asked the user (UAC).
//!
//! The window and the tray never run elevated: they start programs, and those would inherit the rights.
//! Instead this same exe is started once with "runas" for a single, fully described change
//! (the switch as it is now, the switch as it should be). The helper
//!  - accepts only the kinds of switches LogonLoom knows, never a path or command to start,
//!  - writes only when the live value is still the one the user saw,
//!  - reads nothing from and writes nothing to the user's folders (it may run under another account),
//!  - answers with its exit code alone; the caller reads the result back by itself.

use serde::{Deserialize, Serialize};

use crate::changes::{self, Switch};
use crate::core::{self, t};
use crate::{inventory, tf};

pub const ARG: &str = "--elevated-change";

const OK: i32 = 0;
const BAD_REQUEST: i32 = 40;
const CHANGED: i32 = 41;
const DENIED: i32 = 42;
const FAILED: i32 = 43;

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Request {
    from: Switch,
    to: Switch,
}

/// The user said no. Not an error: nothing happened, and nothing should look alarming.
pub fn cancelled() -> &'static str {
    t("已取消，未进行更改。", "Canceled. Nothing was changed.")
}

/// The helper still runs: whether the change will be made is not known yet.
pub fn unfinished() -> &'static str {
    t("更改未在预期时间内完成。请刷新以查看当前状态。", "The change is taking too long. Refresh to see the current state.")
}

/// Started "as administrator" by a user who normally is not one? Then everything it starts would be too.
/// (With UAC turned off, or as the built-in administrator, there is nothing else to be.)
pub fn raised() -> bool {
    elevation_type() == windows::Win32::Security::TokenElevationTypeFull
}

/// Does Windows give this user two tokens, so that "highest privileges" means administrator?
pub fn splits_token() -> bool {
    use windows::Win32::Security::{TokenElevationTypeFull, TokenElevationTypeLimited};
    [TokenElevationTypeFull, TokenElevationTypeLimited].contains(&elevation_type())
}

fn elevation_type() -> windows::Win32::Security::TOKEN_ELEVATION_TYPE {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{GetTokenInformation, TokenElevationType, TokenElevationTypeDefault, TOKEN_ELEVATION_TYPE, TOKEN_QUERY};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut tok = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).is_err() {
            return TokenElevationTypeDefault;
        }
        let mut e = TOKEN_ELEVATION_TYPE::default();
        let mut n = 0;
        let ok = GetTokenInformation(tok, TokenElevationType, Some(&mut e as *mut _ as _), std::mem::size_of::<TOKEN_ELEVATION_TYPE>() as u32, &mut n).is_ok();
        let _ = CloseHandle(tok);
        if ok { e } else { TokenElevationTypeDefault }
    }
}

pub fn is_elevated() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut tok = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).is_err() {
            return false;
        }
        let mut e = TOKEN_ELEVATION::default();
        let mut n = 0;
        let ok = GetTokenInformation(tok, TokenElevation, Some(&mut e as *mut _ as _), std::mem::size_of::<TOKEN_ELEVATION>() as u32, &mut n).is_ok();
        let _ = CloseHandle(tok);
        ok && e.TokenIsElevated != 0
    }
}

/// Would the helper carry this out at all?
fn acceptable(r: &Request) -> Result<(), &'static str> {
    if !r.from.same_place(&r.to) {
        return Err("two different switches");
    }
    let kinds = [r.to.approved.is_some(), r.to.task_path.is_some(), r.to.service.is_some()];
    if kinds.iter().filter(|x| **x).count() != 1 {
        return Err("not exactly one switch");
    }
    let name_ok = |s: &str| !s.is_empty() && s.encode_utf16().count() <= 400 && !s.chars().any(|c| c.is_control());
    if let Some(a) = &r.to.approved {
        if !a.machine || !matches!(a.sub_key.as_str(), "Run" | "Run32" | "StartupFolder") || !name_ok(&a.value_name) {
            return Err("not a switch for all users");
        }
        for s in [&r.from, &r.to] {
            if s.data.is_some() && !s.data_bytes().is_some_and(|b| (1..=32).contains(&b.len())) {
                return Err("bad switch data");
            }
        }
    }
    if let Some(p) = &r.to.task_path {
        let l = p.to_lowercase();
        if !name_ok(p) || !l.starts_with('\\') || l.starts_with(r"\microsoft\") || l.split('\\').any(|x| x == "." || x == "..") || r.to.task_enabled.is_none() || r.from.task_enabled.is_none() {
            return Err("not a task LogonLoom may change");
        }
    }
    if let Some(n) = &r.to.service {
        let start_ok = |s: &Switch| matches!(s.start, Some(2..=4));
        if !name_ok(n) || n.contains(['\\', '/']) || !start_ok(&r.from) || !start_ok(&r.to) {
            return Err("not a service start type");
        }
        if inventory::services::is_windows(n) {
            return Err("a Windows service");
        }
    }
    Ok(())
}

fn encode(r: &Request) -> Result<String, String> {
    Ok(changes::b64::enc(&serde_json::to_vec(r).map_err(|e| e.to_string())?))
}

fn decode(s: &str) -> Option<Request> {
    serde_json::from_slice(&changes::b64::dec(s)?).ok()
}

/// The helper process. Called before anything of the user's folders is touched.
pub fn serve(arg: &str) -> i32 {
    unsafe {
        use windows::Win32::System::LibraryLoader::{SetDefaultDllDirectories, LOAD_LIBRARY_SEARCH_SYSTEM32};
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
    }
    let Some(r) = decode(arg) else { return BAD_REQUEST };
    if acceptable(&r).is_err() {
        return BAD_REQUEST;
    }
    match changes::read_like(&r.from) {
        Ok(now) if now.same(&r.from) => {}
        Ok(_) => return CHANGED,
        Err(_) => return FAILED,
    }
    match changes::apply(&r.to) {
        Ok(()) => {}
        Err(changes::Fail::Denied) => return DENIED,
        Err(_) => {
            // A service's start type takes two writes: do not leave it half way.
            if r.from.service.is_some() {
                let _ = changes::apply(&r.from);
            }
            return FAILED;
        }
    }
    if changes::read_like(&r.to).is_ok_and(|now| now.same(&r.to)) { OK } else { FAILED }
}

/// Ask Windows for permission and have this one change made. Blocks until the user has answered.
pub fn change(from: &Switch, to: &Switch) -> Result<(), String> {
    let r = Request { from: from.clone(), to: to.clone() };
    acceptable(&r).map_err(|e| tf!("无法更改此项目：{}", "This item can't be changed: {}", e))?;
    let arg = encode(&r)?;
    // The shell wants a single-threaded apartment; callers live in others.
    let code = std::thread::spawn(move || run_helper(&arg)).join().map_err(|_| "helper thread".to_string())??;
    core::log(format!("elevated change of {} -> exit {code}", to.place()));
    match code {
        OK => Ok(()),
        CHANGED => Err(t("此设置刚刚被其他应用更改。请刷新后重试。", "Another app just changed this setting. Refresh and try again.").into()),
        DENIED => Err(t("Windows 拒绝了此更改。此项目可能受安全软件或组织策略保护。", "Windows refused this change. The item may be protected by security software or a policy.").into()),
        c => Err(tf!("无法以管理员身份完成更改（代码 {}）。", "The change couldn't be made as administrator (code {}).", c)),
    }
}

fn run_helper(arg: &str) -> Result<i32, String> {
    use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, WAIT_OBJECT_0};
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE};
    use windows::Win32::System::Threading::{GetCurrentProcessId, GetExitCodeProcess, WaitForSingleObject};
    use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId, SW_HIDE};
    use windows::core::{w, PCWSTR};
    unsafe {
        let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE).is_ok();
        let exe = core::paths::exe();
        let file = core::wide(&exe.to_string_lossy());
        // What the user approves is what runs: while the prompt is open nothing can replace or rename the file.
        let _hold = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new().read(true).share_mode(1).open(&exe).map_err(|e| e.to_string())?
        };
        let params = core::wide(&format!("{ARG} {arg}"));
        // With our window as the owner the prompt comes to the front instead of blinking in the taskbar.
        let front = GetForegroundWindow();
        let mut pid = 0;
        GetWindowThreadProcessId(front, Some(&mut pid));
        let mut i = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
            hwnd: if pid == GetCurrentProcessId() { front } else { Default::default() },
            lpVerb: w!("runas"),
            lpFile: PCWSTR(file.as_ptr()),
            lpParameters: PCWSTR(params.as_ptr()),
            nShow: SW_HIDE.0,
            ..Default::default()
        };
        let r = ShellExecuteExW(&mut i);
        let out = match r {
            Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => Err(cancelled().to_string()),
            Err(e) => Err(tf!("无法获取管理员权限：{}", "Couldn't get administrator rights: {}", e.message())),
            Ok(()) if i.hProcess.is_invalid() => Err("no helper process".into()),
            Ok(()) => {
                let done = WaitForSingleObject(i.hProcess, 60_000) == WAIT_OBJECT_0;
                let mut code = 0u32;
                let got = GetExitCodeProcess(i.hProcess, &mut code);
                let _ = CloseHandle(i.hProcess);
                match got {
                    // Never killed: it may be in the middle of its one write. The caller reads the live value.
                    _ if !done => Err(unfinished().into()),
                    Ok(()) => Ok(code as i32),
                    Err(e) => Err(e.message()),
                }
            }
        };
        if com {
            CoUninitialize();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inventory::ApprovedRef;

    fn run(machine: bool, sub: &str, on: bool) -> Switch {
        let s = Switch { approved: Some(ApprovedRef { machine, sub_key: sub.into(), value_name: "App \"x\" 测试".into() }), ..Default::default() };
        changes::target(&s, on)
    }

    #[test]
    fn helper_takes_only_known_switches() {
        let ok = Request { from: run(true, "Run", true), to: run(true, "Run", false) };
        assert!(acceptable(&ok).is_ok());
        let back = decode(&encode(&ok).unwrap()).unwrap();
        assert!(back.from == ok.from && back.to == ok.to);
        // Not for this user's own switches, other keys, or two different places.
        assert!(acceptable(&Request { from: run(false, "Run", true), to: run(false, "Run", false) }).is_err());
        assert!(acceptable(&Request { from: run(true, r"..\Run", true), to: run(true, r"..\Run", false) }).is_err());
        assert!(acceptable(&Request { from: run(true, "Run", true), to: run(true, "Run32", false) }).is_err());
        let task = |p: &str, on| Switch { task_path: Some(p.into()), task_enabled: Some(on), ..Default::default() };
        assert!(acceptable(&Request { from: task(r"\Vendor\Update", true), to: task(r"\Vendor\Update", false) }).is_ok());
        assert!(acceptable(&Request { from: task(r"\Microsoft\Windows\X", true), to: task(r"\Microsoft\Windows\X", false) }).is_err());
        assert!(acceptable(&Request { from: task(r"\A\..\Microsoft\X", true), to: task(r"\A\..\Microsoft\X", false) }).is_err());
        let svc = |n: &str, start| Switch { service: Some(n.into()), start: Some(start), ..Default::default() };
        assert!(acceptable(&Request { from: svc("LogonLoomNoSuchService", 2), to: svc("LogonLoomNoSuchService", 3) }).is_ok());
        assert!(acceptable(&Request { from: svc("LogonLoomNoSuchService", 2), to: svc("LogonLoomNoSuchService", 0) }).is_err());
        assert!(acceptable(&Request { from: svc("EventLog", 2), to: svc("EventLog", 3) }).is_err());
        // A mixture of two kinds.
        let mut two = ok.clone();
        two.from.service = Some("x".into());
        two.to.service = Some("x".into());
        assert!(acceptable(&two).is_err());
        assert_eq!(serve("not base64 !"), BAD_REQUEST);
    }
}
