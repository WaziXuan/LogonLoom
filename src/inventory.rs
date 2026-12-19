//! Read-only inventory of everything that starts with Windows.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use winreg::enums::*;
use winreg::RegKey;

use crate::core::{self, expand_env, file_exists, split_command, t};
use crate::tasks;
use crate::tf;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SourceKind { Run, RunOnce, StartupFolder, Task, Service, Special }

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeState { Enabled, Disabled, Unknown }

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tier { Mine, ThirdParty, Windows }

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Health { Ok, Info, Warning, Error }

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileState { Present, Missing, Unknown }

/// Where Explorer keeps the on/off switch for a Run value or startup-folder file.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct ApprovedRef {
    pub machine: bool,
    /// Run, Run32 or StartupFolder
    pub sub_key: String,
    pub value_name: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct StartupEntry {
    pub id: String,
    pub kind: SourceKind,
    pub machine: bool,
    /// Registry key, folder file path, task path, service name...
    pub location: String,
    pub value_name: String,
    pub name: String,
    pub raw_command: String,
    pub exe: Option<String>,
    pub args: String,
    pub work_dir: String,
    pub state: NativeState,
    pub file: FileState,
    pub publisher: String,
    pub signature: String,
    pub tier: Tier,
    pub health: Health,
    pub health_note: String,
    pub can_toggle: bool,
    pub toggle_block: String,
    pub can_take_over: bool,
    /// Why the startup plan cannot have it.
    #[serde(default)]
    pub take_block: String,
    pub approved: Option<ApprovedRef>,
    pub managed: bool,
    pub source_label: String,
    pub extra: String,
    pub fingerprint: String,
    pub ambiguous_path: bool,
    pub elevated: bool,
    /// Changing it takes administrator rights: Windows asks first.
    #[serde(default)]
    pub needs_admin: bool,
}

impl StartupEntry {
    fn new(kind: SourceKind, machine: bool, id: String, location: String, value_name: String, name: String, raw: String, label: String) -> Self {
        StartupEntry {
            id, kind, machine, location, value_name, name, raw_command: raw, exe: None, args: String::new(), work_dir: String::new(),
            state: NativeState::Enabled, file: FileState::Unknown, publisher: String::new(), signature: String::new(), tier: Tier::ThirdParty,
            health: Health::Ok, health_note: String::new(), can_toggle: false, toggle_block: String::new(), can_take_over: false, take_block: String::new(), approved: None,
            managed: false, source_label: label, extra: String::new(), fingerprint: String::new(), ambiguous_path: false, elevated: false, needs_admin: false,
        }
    }
    fn warn(&mut self, h: Health, note: impl Into<String>) {
        let note = note.into();
        if h > self.health {
            self.health = h;
        }
        if !self.health_note.is_empty() {
            self.health_note.push_str("；");
        }
        self.health_note.push_str(&note);
    }
}

// ---------------------------------------------------------------- StartupApproved

pub mod approved {
    use super::*;
    pub const BASE: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved";

    fn hive(machine: bool) -> RegKey {
        RegKey::predef(if machine { HKEY_LOCAL_MACHINE } else { HKEY_CURRENT_USER })
    }

    /// Raw 12-byte value, or None when absent (absent = enabled).
    pub fn read(r: &ApprovedRef) -> Option<Vec<u8>> {
        try_read(r).ok().flatten()
    }

    /// Like `read`, but "could not read" is an error instead of looking like "absent = enabled".
    pub fn try_read(r: &ApprovedRef) -> std::io::Result<Option<Vec<u8>>> {
        let absent = |e: std::io::Error| if e.kind() == std::io::ErrorKind::NotFound { Ok(None) } else { Err(e) };
        let k = match hive(r.machine).open_subkey_with_flags(format!("{BASE}\\{}", r.sub_key), KEY_READ | KEY_WOW64_64KEY) {
            Ok(k) => k,
            Err(e) => return absent(e),
        };
        match k.get_raw_value(&r.value_name) {
            Ok(v) => Ok(Some(v.bytes.into_owned())),
            Err(e) => absent(e),
        }
    }

    /// On/off for display; unreadable = Unknown.
    pub fn state(r: &ApprovedRef) -> NativeState {
        try_read(r).map(|d| parse(d.as_deref())).unwrap_or(NativeState::Unknown)
    }

    pub fn parse(data: Option<&[u8]>) -> NativeState {
        match data {
            None => NativeState::Enabled,
            Some(d) if d.is_empty() => NativeState::Unknown,
            Some(d) => if d[0] & 1 == 0 { NativeState::Enabled } else { NativeState::Disabled },
        }
    }

    /// Explorer's format: 02/03 + 3 zero bytes + FILETIME of the change (only for disabled).
    pub fn compose(enabled: bool) -> Vec<u8> {
        let mut v = vec![0u8; 12];
        v[0] = if enabled { 0x02 } else { 0x03 };
        if !enabled {
            let ft = core::local_to_filetime(chrono::Local::now());
            v[4..12].copy_from_slice(&ft.to_le_bytes());
        }
        v
    }

    /// Write raw bytes, or delete the value when `data` is None.
    pub fn write(r: &ApprovedRef, data: Option<&[u8]>) -> std::io::Result<()> {
        let (k, _) = hive(r.machine).create_subkey_with_flags(format!("{BASE}\\{}", r.sub_key), KEY_READ | KEY_SET_VALUE | KEY_WOW64_64KEY)?;
        match data {
            Some(d) => k.set_raw_value(&r.value_name, &winreg::RegValue { bytes: std::borrow::Cow::Owned(d.to_vec()), vtype: REG_BINARY }),
            None => match k.delete_value(&r.value_name) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                x => x,
            },
        }
    }

    pub fn hex(d: Option<&[u8]>) -> String {
        match d {
            None => "(none)".into(),
            Some(d) => d.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" "),
        }
    }
}

// ---------------------------------------------------------------- shortcuts

#[derive(Debug, Clone, Default)]
pub struct LinkInfo {
    pub target: String,
    pub args: String,
    pub work_dir: String,
}

pub fn read_shortcut(lnk: &str) -> Option<LinkInfo> {
    use windows::Win32::System::Com::{CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER, STGM_READ};
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::{Interface, PCWSTR};
    tasks::com_init();
    unsafe {
        let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let pf: IPersistFile = sl.cast().ok()?;
        let w = core::wide(lnk);
        pf.Load(PCWSTR(w.as_ptr()), STGM_READ).ok()?;
        let mut buf = vec![0u16; 2048];
        let _ = sl.GetPath(&mut buf, std::ptr::null_mut(), 0);
        let target = core::from_wide(&buf);
        let mut a = vec![0u16; 4096];
        let _ = sl.GetArguments(&mut a);
        let mut d = vec![0u16; 2048];
        let _ = sl.GetWorkingDirectory(&mut d);
        Some(LinkInfo { target, args: core::from_wide(&a), work_dir: core::from_wide(&d) })
    }
}

// ---------------------------------------------------------------- file facts

pub mod facts {
    use super::*;
    use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
    use windows::core::PCWSTR;

    static CACHE: Mutex<Option<HashMap<String, (String, String)>>> = Mutex::new(None);

    /// (company name from version info, signature label). Signature check only when `verify`.
    pub fn get(path: &str, verify: bool) -> (String, String) {
        // With its size and time: an update puts another file at the same path.
        let m = std::fs::metadata(path).ok();
        let key = format!("{}|{verify}|{:?}", path.to_lowercase(), m.map(|m| (m.len(), m.modified().ok())));
        if let Some(v) = CACHE.lock().unwrap().get_or_insert_with(HashMap::new).get(&key) {
            return v.clone();
        }
        let company = company(path).unwrap_or_default();
        let sig = if verify { signature(path) } else { String::new() };
        let v = (company, sig);
        CACHE.lock().unwrap().get_or_insert_with(HashMap::new).insert(key, v.clone());
        v
    }

    fn company(path: &str) -> Option<String> {
        unsafe {
            let w = core::wide(path);
            let size = GetFileVersionInfoSizeW(PCWSTR(w.as_ptr()), None);
            if size == 0 {
                return None;
            }
            let mut buf = vec![0u8; size as usize];
            GetFileVersionInfoW(PCWSTR(w.as_ptr()), None, size, buf.as_mut_ptr() as _).ok()?;
            // First translation.
            let mut p: *mut std::ffi::c_void = std::ptr::null_mut();
            let mut n = 0u32;
            let tq = core::wide(r"\VarFileInfo\Translation");
            let (lang, cp) = if VerQueryValueW(buf.as_ptr() as _, PCWSTR(tq.as_ptr()), &mut p, &mut n).as_bool() && n >= 4 {
                let pair = std::slice::from_raw_parts(p as *const u16, 2);
                (pair[0], pair[1])
            } else {
                (0x0409, 0x04B0)
            };
            for (l, c) in [(lang, cp), (0x0409, 0x04B0), (0x0409, 0x04E4), (0x0804, 0x04B0)] {
                let q = core::wide(&format!("\\StringFileInfo\\{l:04x}{c:04x}\\CompanyName"));
                if VerQueryValueW(buf.as_ptr() as _, PCWSTR(q.as_ptr()), &mut p, &mut n).as_bool() && n > 0 {
                    let s = String::from_utf16_lossy(std::slice::from_raw_parts(p as *const u16, n as usize));
                    let s = s.trim_end_matches('\0').trim().to_string();
                    if !s.is_empty() {
                        return Some(s);
                    }
                }
            }
            None
        }
    }

    /// Embedded Authenticode signature check (no catalog lookup, no network revocation).
    pub fn signature(path: &str) -> String {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Security::WinTrust::*;
        unsafe {
            let w = core::wide(path);
            let mut file = WINTRUST_FILE_INFO {
                cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
                pcwszFilePath: PCWSTR(w.as_ptr()),
                ..Default::default()
            };
            let mut data = WINTRUST_DATA {
                cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
                dwUIChoice: WTD_UI_NONE,
                fdwRevocationChecks: WTD_REVOKE_NONE,
                dwUnionChoice: WTD_CHOICE_FILE,
                dwStateAction: WTD_STATEACTION_VERIFY,
                dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL,
                ..Default::default()
            };
            data.Anonymous.pFile = &mut file;
            let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
            let r = WinVerifyTrust(HWND(-1isize as _), &mut action, &mut data as *mut _ as _);
            data.dwStateAction = WTD_STATEACTION_CLOSE;
            let _ = WinVerifyTrust(HWND(-1isize as _), &mut action, &mut data as *mut _ as _);
            match r as u32 {
                0 => t("已签名", "Signed").into(),
                0x800B0100 => t("未签名", "Unsigned").into(),
                _ => tf!("签名无效 (0x{:08X})", "Invalid signature (0x{:08X})", r as u32),
            }
        }
    }
}

// ---------------------------------------------------------------- scanning

pub struct ScanOptions<'a> {
    pub verify_signatures: bool,
    pub mine_ids: &'a [String],
    pub managed_origin_ids: &'a [String],
}

#[derive(Serialize, Deserialize, Default)]
pub struct ScanResult {
    pub entries: Vec<StartupEntry>,
    pub errors: Vec<String>,
    pub took_ms: u128,
}

pub const SELF_TASK_ID: &str = r"task:\logonloom";

pub fn scan(opt: &ScanOptions) -> ScanResult {
    let started = std::time::Instant::now();
    let mut r = ScanResult::default();
    // The slow sources (Task Scheduler, WMI) run next to the registry ones; the order of the results is fixed.
    let part = |f: &dyn Fn(&mut ScanResult)| {
        tasks::com_init();
        let mut r = ScanResult::default();
        f(&mut r);
        r
    };
    let parts = std::thread::scope(|s| {
        [
            s.spawn(|| part(&|r| {
                scan_run(r);
                scan_folders(r);
            })),
            s.spawn(|| part(&scan_tasks)),
            s.spawn(|| part(&|r| {
                scan_services(r);
                scan_special(r);
            })),
            s.spawn(|| part(&scan_wmi)),
        ]
        .map(|h| h.join().unwrap_or_default())
    });
    for p in parts {
        r.entries.extend(p.entries);
        r.errors.extend(p.errors);
    }
    // File checks and version info (and signatures, when asked for).
    let n = (r.entries.len() / 6).max(1);
    std::thread::scope(|s| {
        for c in r.entries.chunks_mut(n) {
            s.spawn(|| {
                tasks::com_init();
                c.iter_mut().for_each(|e| finish(e, opt));
            });
        }
    });
    r.entries.sort_by(|a, b| (a.tier, a.name.to_lowercase()).cmp(&(b.tier, b.name.to_lowercase())));
    r.took_ms = started.elapsed().as_millis();
    r
}

fn hkey(machine: bool) -> RegKey {
    RegKey::predef(if machine { HKEY_LOCAL_MACHINE } else { HKEY_CURRENT_USER })
}

fn scan_run(r: &mut ScanResult) {
    // (machine, view flag, path, is RunOnce, StartupApproved sub key, label)
    let srcs: [(bool, u32, &str, bool, &str, &str); 6] = [
        (false, KEY_WOW64_64KEY, r"Software\Microsoft\Windows\CurrentVersion\Run", false, "Run", t("注册表", "Registry")),
        (false, KEY_WOW64_64KEY, r"Software\Microsoft\Windows\CurrentVersion\RunOnce", true, "", t("注册表（仅一次）", "Registry (once)")),
        (true, KEY_WOW64_64KEY, r"Software\Microsoft\Windows\CurrentVersion\Run", false, "Run", t("注册表（所有用户）", "Registry (all users)")),
        (true, KEY_WOW64_32KEY, r"Software\Microsoft\Windows\CurrentVersion\Run", false, "Run32", t("注册表（所有用户）", "Registry (all users)")),
        (true, KEY_WOW64_64KEY, r"Software\Microsoft\Windows\CurrentVersion\RunOnce", true, "", t("注册表（仅一次）", "Registry (once)")),
        (true, KEY_WOW64_32KEY, r"Software\Microsoft\Windows\CurrentVersion\RunOnce", true, "", t("注册表（仅一次）", "Registry (once)")),
    ];
    for (machine, view, path, once, ap, label) in srcs {
        let Ok(k) = hkey(machine).open_subkey_with_flags(path, KEY_READ | view) else { continue };
        let view_tag = if view == KEY_WOW64_32KEY { "32" } else { "64" };
        for (name, val) in k.enum_values().filter_map(Result::ok) {
            let Some(raw) = run_text(&val) else { continue };
            let hive = if machine { "hklm" } else { "hkcu" };
            let kind = if once { SourceKind::RunOnce } else { SourceKind::Run };
            let id = format!("{}:{hive}:{view_tag}:{}", if once { "runonce" } else { "run" }, name.to_lowercase());
            let loc = format!("{}\\{path}", if machine { "HKLM" } else { "HKCU" });
            let mut e = StartupEntry::new(kind, machine, id, loc, name.clone(), name.clone(), raw.clone(), label.into());
            let p = split_command(&raw, &file_exists);
            e.exe = p.exe;
            e.args = p.args;
            e.ambiguous_path = p.ambiguous;
            if !ap.is_empty() {
                let a = ApprovedRef { machine, sub_key: ap.into(), value_name: name };
                e.state = approved::state(&a);
                e.approved = Some(a);
            }
            r.entries.push(e);
        }
    }
}

/// Is the autostart entry itself (Run value, file in a Startup folder) still there?
/// Its on/off switch can outlive it, and "no switch" would read as "on". None = cannot tell / other kinds.
pub fn entry_exists(entry_id: &str, location: &str, value_name: &str) -> Option<bool> {
    let found = |r: std::io::Result<()>| match r {
        Ok(()) => Some(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    };
    if entry_id.starts_with("folder:") {
        return found(std::fs::metadata(location).map(|_| ()));
    }
    let (hive, path) = location.split_once('\\')?;
    let view = match entry_id.strip_prefix("run:")?.split(':').nth(1)? {
        "32" => KEY_WOW64_32KEY,
        _ => KEY_WOW64_64KEY,
    };
    found(hkey(hive == "HKLM").open_subkey_with_flags(path, KEY_READ | view).and_then(|k| k.get_raw_value(value_name).map(|_| ())))
}

/// What the entry says right now, as `raw_command` has it. None = cannot tell / other kinds.
pub fn command_now(e: &StartupEntry) -> Option<String> {
    match e.kind {
        SourceKind::StartupFolder if e.location.to_lowercase().ends_with(".lnk") => read_shortcut(&e.location).map(|l| link_command(&l)),
        SourceKind::Run => {
            let view = if e.id.split(':').nth(2) == Some("32") { KEY_WOW64_32KEY } else { KEY_WOW64_64KEY };
            let k = hkey(e.machine).open_subkey_with_flags(e.location.split_once('\\')?.1, KEY_READ | view).ok()?;
            run_text(&k.get_raw_value(&e.value_name).ok()?)
        }
        _ => None,
    }
}

/// Certainly, or perhaps: a command that can be read for this kind of entry but not now counts as changed.
pub fn command_changed(e: &StartupEntry) -> bool {
    let readable = e.kind == SourceKind::Run || (e.kind == SourceKind::StartupFolder && e.location.to_lowercase().ends_with(".lnk"));
    readable && command_now(e).as_deref() != Some(e.raw_command.as_str())
}

fn run_text(val: &winreg::RegValue) -> Option<String> {
    matches!(val.vtype, REG_SZ | REG_EXPAND_SZ).then(|| String::from_utf16_lossy(&val.bytes.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()).trim_end_matches('\0').to_string())
}

fn link_command(li: &LinkInfo) -> String {
    format!("{} {}", core::quote(&li.target), li.args).trim().to_string()
}

fn scan_folders(r: &mut ScanResult) {
    let user = known_folder(true);
    let common = known_folder(false);
    for (machine, dir) in [(false, user), (true, common)] {
        let Some(dir) = dir else { continue };
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for f in rd.filter_map(Result::ok) {
            let p = f.path();
            let fname = f.file_name().to_string_lossy().to_string();
            if fname.eq_ignore_ascii_case("desktop.ini") || p.is_dir() {
                continue;
            }
            let label = if machine { t("公共启动文件夹", "Common Startup folder") } else { t("启动文件夹", "Startup folder") };
            let id = format!("folder:{}:{}", if machine { "common" } else { "user" }, fname.to_lowercase());
            let name = Path::new(&fname).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or(fname.clone());
            let ps = p.to_string_lossy().to_string();
            let mut e = StartupEntry::new(SourceKind::StartupFolder, machine, id, ps.clone(), fname.clone(), name, ps.clone(), label.into());
            if fname.to_lowercase().ends_with(".lnk") {
                if let Some(li) = read_shortcut(&ps) {
                    e.raw_command = link_command(&li);
                    e.exe = if li.target.is_empty() { None } else { Some(li.target) };
                    e.args = li.args;
                    e.work_dir = li.work_dir;
                }
            } else {
                e.exe = Some(ps.clone());
            }
            let a = ApprovedRef { machine, sub_key: "StartupFolder".into(), value_name: fname };
            e.state = approved::state(&a);
            e.approved = Some(a);
            r.entries.push(e);
        }
    }
}

fn known_folder(user: bool) -> Option<PathBuf> {
    if user {
        std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join(r"Microsoft\Windows\Start Menu\Programs\Startup"))
    } else {
        std::env::var_os("ProgramData").map(|a| PathBuf::from(a).join(r"Microsoft\Windows\Start Menu\Programs\StartUp"))
    }
}

fn scan_tasks(r: &mut ScanResult) {
    let list = match tasks::all() {
        Ok(l) => l,
        Err(e) => {
            r.errors.push(tf!("无法读取计划任务：{}", "Couldn't read scheduled tasks: {}", e));
            return;
        }
    };
    let now = chrono::Local::now();
    let logon = core::session::logon_time();
    let boot = core::session::boot_time();
    for ti in list {
        let is_ms = ti.path.to_lowercase().starts_with(r"\microsoft\");
        let startupish = ti.has_logon_or_boot();
        if is_ms && !startupish {
            continue;
        }
        let a0 = ti.exec_actions.first().cloned().unwrap_or_default();
        let raw = if ti.exec_actions.is_empty() {
            tf!("（{} 个非程序操作）", "({} non-program actions)", ti.other_actions)
        } else {
            ti.exec_actions.iter().map(|a| format!("{} {}", core::quote(&expand_env(a.path.trim().trim_matches('"'))), a.args).trim().to_string()).collect::<Vec<_>>().join(" && ")
        };
        let id = format!("task:{}", ti.path.to_lowercase());
        let mut e = StartupEntry::new(SourceKind::Task, true, id, ti.path.clone(), String::new(), tasks::short_name(&ti.name).to_string(), raw, t("计划任务", "Scheduled task").into());
        if !a0.path.is_empty() {
            let p = split_command(&format!("{} {}", core::quote(&a0.path.replace('"', "")), a0.args), &file_exists);
            e.exe = p.exe;
            e.args = a0.args.clone();
            e.work_dir = a0.work_dir.clone();
            if let Some(x) = e.exe.clone() {
                if !Path::new(&x).is_absolute() && !a0.work_dir.is_empty() {
                    e.exe = Some(Path::new(&expand_env(a0.work_dir.trim_matches('"'))).join(&x).to_string_lossy().to_string());
                }
            }
        }
        e.state = if ti.enabled { NativeState::Enabled } else { NativeState::Disabled };
        e.elevated = ti.highest;
        if !is_ms {
            let block = tasks::plan_block(&ti);
            e.can_take_over = block.is_none();
            e.take_block = block.unwrap_or_default().into();
        }
        let trig: Vec<String> = ti.triggers.iter().map(|(ty, en, delay, _)| {
            let n = match *ty {
                tasks::TRIGGER_LOGON => t("登录时", "at logon").to_string(),
                tasks::TRIGGER_BOOT => t("开机时", "at boot").to_string(),
                1 => t("一次", "once").into(),
                2 => t("每天", "daily").into(),
                3 => t("每周", "weekly").into(),
                0 => t("事件", "event").into(),
                6 => t("空闲时", "idle").into(),
                7 => t("注册时", "on registration").into(),
                11 => t("会话变化", "session change").into(),
                x => format!("#{x}"),
            };
            format!("{n}{}{}", if delay.is_empty() { String::new() } else { format!(" +{delay}") }, if *en { "" } else { t("（已禁用）", "(disabled)") })
        }).collect();
        e.extra = format!("{}{}", trig.join(", "), if ti.highest { t("；最高权限", "; highest privileges") } else { "" });
        e.extra.push_str(&match ti.last_run {
            Some(lr) => tf!("；上次 {} {}", "; last {} {}", lr.format("%m-%d %H:%M:%S"), tasks::result_text(ti.last_result)),
            None => t("；从未运行", "; never run").to_string(),
        });
        // Health.
        if ti.enabled && ti.last_run.is_some() && tasks::is_failure(ti.last_result) {
            e.warn(Health::Error, tf!("上次运行失败：{}", "Last run failed: {}", tasks::result_text(ti.last_result)));
        }
        if ti.enabled && startupish {
            let mut expect = None;
            for (ty, en, delay, _) in &ti.triggers {
                if !en {
                    continue;
                }
                let base = if *ty == tasks::TRIGGER_LOGON { logon } else if *ty == tasks::TRIGGER_BOOT { Some(boot) } else { None };
                if let Some(b) = base {
                    let d = tasks::parse_duration(delay).unwrap_or_default();
                    expect = Some(b + chrono::Duration::from_std(d).unwrap_or_default());
                }
            }
            if let Some(due) = expect {
                let grace = chrono::Duration::minutes(3);
                let ran = ti.last_run.map(|lr| lr >= due - chrono::Duration::seconds(5)).unwrap_or(false);
                if !ran && now > due + grace {
                    e.warn(Health::Warning, t("此任务应在本次登录后运行，但未运行", "Should have run after this sign-in, but didn't"));
                }
            }
        }
        r.entries.push(e);
    }
}

pub mod services {
    use super::*;
    use std::io;
    use windows::Win32::System::Services::*;
    use windows::core::PCWSTR;

    const ROOT: &str = r"SYSTEM\CurrentControlSet\Services";

    fn key(name: &str) -> io::Result<RegKey> {
        RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey_with_flags(format!("{ROOT}\\{name}"), KEY_READ)
    }

    /// (start type, automatic with delay)
    pub fn read_start(name: &str) -> io::Result<(u32, bool)> {
        let k = key(name)?;
        let start: u32 = k.get_value("Start")?;
        Ok((start, start == 2 && k.get_value::<u32, _>("DelayedAutostart").unwrap_or(0) == 1))
    }

    /// Belongs to Windows (or cannot be told): never changed.
    pub fn windows_exe(exe: Option<&str>) -> bool {
        exe.is_none_or(core::is_under_windows)
    }

    pub fn is_windows(name: &str) -> bool {
        match key(name) {
            Ok(k) => windows_exe(split_command(&k.get_value::<String, _>("ImagePath").unwrap_or_default(), &file_exists).exe.as_deref()),
            // No such service: the write will say so.
            Err(_) => false,
        }
    }

    pub fn start_text(start: u32, delayed: bool) -> &'static str {
        match (start, delayed) {
            (2, true) => t("自动（延迟启动）", "Automatic (delayed start)"),
            (2, _) => t("自动", "Automatic"),
            (3, _) => t("手动", "Manual"),
            (4, _) => t("已禁用", "Disabled"),
            _ => t("未知", "Unknown"),
        }
    }

    /// Start type only; a running service keeps running.
    pub fn set_start(name: &str, start: u32, delayed: bool) -> windows::core::Result<()> {
        unsafe {
            let scm = OpenSCManagerW(None, None, SC_MANAGER_CONNECT)?;
            let w = core::wide(name);
            let r = OpenServiceW(scm, PCWSTR(w.as_ptr()), SERVICE_CHANGE_CONFIG).and_then(|h| {
                let r = ChangeServiceConfigW(h, ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE), SERVICE_START_TYPE(start), SERVICE_ERROR(SERVICE_NO_CHANGE), None, None, None, None, None, None, None).and_then(|_| {
                    if start != 2 {
                        return Ok(());
                    }
                    let d = SERVICE_DELAYED_AUTO_START_INFO { fDelayedAutostart: delayed.into() };
                    ChangeServiceConfig2W(h, SERVICE_CONFIG_DELAYED_AUTO_START_INFO, Some(&d as *const _ as *const _))
                });
                let _ = CloseServiceHandle(h);
                r
            });
            let _ = CloseServiceHandle(scm);
            r
        }
    }
}

fn scan_services(r: &mut ScanResult) {
    // Services LogonLoom has switched to manual stay in the list, or there would be no way back.
    let changed: std::collections::HashSet<String> = crate::changes::history().into_iter().filter(|r| r.after.service.is_some()).map(|r| r.entry_id).collect();
    let Ok(root) = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey_with_flags(r"SYSTEM\CurrentControlSet\Services", KEY_READ) else { return };
    let status = service_status_map();
    for name in root.enum_keys().filter_map(Result::ok) {
        let Ok(k) = root.open_subkey_with_flags(&name, KEY_READ) else { continue };
        let start: u32 = k.get_value("Start").unwrap_or(99);
        let ty: u32 = k.get_value("Type").unwrap_or(0);
        let id = format!("service:{}", name.to_lowercase());
        if (start != 2 && !changed.contains(&id)) || ty & 0x30 == 0 {
            continue;
        }
        let delayed: u32 = k.get_value("DelayedAutostart").unwrap_or(0);
        let image: String = k.get_value("ImagePath").unwrap_or_default();
        let mut display: String = k.get_value("DisplayName").unwrap_or_else(|_| name.clone());
        if display.starts_with('@') {
            display = name.clone();
        }
        let mut e = StartupEntry::new(SourceKind::Service, true, id, format!(r"HKLM\SYSTEM\CurrentControlSet\Services\{name}"), name.clone(), display, image.clone(), t("服务", "Service").into());
        e.state = if start == 2 { NativeState::Enabled } else { NativeState::Disabled };
        let p = split_command(&image, &file_exists);
        e.exe = p.exe;
        e.args = p.args;
        e.ambiguous_path = p.ambiguous;
        e.extra = format!("{}{}", services::start_text(start, start == 2 && delayed == 1), match status.get(&name.to_lowercase()) {
            Some(4) => t("；运行中", "; running"),
            Some(1) => t("；已停止", "; stopped"),
            Some(_) => t("；状态正在更改", "; pending"),
            None => "",
        });
        e.elevated = true;
        r.entries.push(e);
    }
}

fn service_status_map() -> HashMap<String, u32> {
    use windows::Win32::System::Services::*;
    let mut m = HashMap::new();
    unsafe {
        let Ok(scm) = OpenSCManagerW(None, None, SC_MANAGER_ENUMERATE_SERVICE) else { return m };
        let mut needed = 0u32;
        let mut count = 0u32;
        let mut resume = 0u32;
        let _ = EnumServicesStatusExW(scm, SC_ENUM_PROCESS_INFO, SERVICE_WIN32, SERVICE_STATE_ALL, None, &mut needed, &mut count, Some(&mut resume), None);
        let mut buf = vec![0u8; needed as usize + 4096];
        resume = 0;
        if EnumServicesStatusExW(scm, SC_ENUM_PROCESS_INFO, SERVICE_WIN32, SERVICE_STATE_ALL, Some(&mut buf), &mut needed, &mut count, Some(&mut resume), None).is_ok() {
            let arr = std::slice::from_raw_parts(buf.as_ptr() as *const ENUM_SERVICE_STATUS_PROCESSW, count as usize);
            for s in arr {
                let n = s.lpServiceName.to_string().unwrap_or_default().to_lowercase();
                m.insert(n, s.ServiceStatusProcess.dwCurrentState.0);
            }
        }
        let _ = CloseServiceHandle(scm);
    }
    m
}

fn scan_special(r: &mut ScanResult) {
    let lm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let cu = RegKey::predef(HKEY_CURRENT_USER);
    // Winlogon Shell / Userinit: report only when not the Windows default.
    if let Ok(k) = lm.open_subkey_with_flags(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon", KEY_READ | KEY_WOW64_64KEY) {
        for (v, default) in [("Shell", "explorer.exe"), ("Userinit", r"c:\windows\system32\userinit.exe,")] {
            let val: String = k.get_value(v).unwrap_or_default();
            if !val.is_empty() && val.trim().to_lowercase() != default {
                let mut e = StartupEntry::new(SourceKind::Special, true, format!("winlogon:{}", v.to_lowercase()), r"HKLM\...\Winlogon".into(), v.into(), format!("Winlogon {v}"), val, "Winlogon".into());
                e.warn(Health::Warning, t("与 Windows 默认值不同", "Different from the Windows default"));
                r.entries.push(e);
            }
        }
    }
    // Policies\Explorer\Run (both hives).
    for (machine, root) in [(false, &cu), (true, &lm)] {
        if let Ok(k) = root.open_subkey_with_flags(r"Software\Microsoft\Windows\CurrentVersion\Policies\Explorer\Run", KEY_READ | KEY_WOW64_64KEY) {
            for (name, _) in k.enum_values().filter_map(Result::ok) {
                let raw: String = k.get_value(&name).unwrap_or_default();
                let mut e = StartupEntry::new(SourceKind::Special, machine, format!("policyrun:{}:{}", if machine { "hklm" } else { "hkcu" }, name.to_lowercase()),
                    format!(r"{}\...\Policies\Explorer\Run", if machine { "HKLM" } else { "HKCU" }), name.clone(), name, raw.clone(), t("策略 Run", "Policy Run").into());
                let p = split_command(&raw, &file_exists);
                e.exe = p.exe;
                e.args = p.args;
                r.entries.push(e);
            }
        }
    }
    // IFEO debuggers (process hijack).
    if let Ok(k) = lm.open_subkey_with_flags(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options", KEY_READ | KEY_WOW64_64KEY) {
        for sub in k.enum_keys().filter_map(Result::ok) {
            let Ok(s) = k.open_subkey_with_flags(&sub, KEY_READ) else { continue };
            if let Ok(dbg) = s.get_value::<String, _>("Debugger") {
                if dbg.trim().is_empty() {
                    continue;
                }
                let mut e = StartupEntry::new(SourceKind::Special, true, format!("ifeo:{}", sub.to_lowercase()), r"HKLM\...\Image File Execution Options".into(), sub.clone(),
                    tf!("{} 的调试器", "Debugger for {}", sub), dbg, "IFEO".into());
                e.warn(Health::Info, t("启动此应用时将改为运行调试器", "Starting this app runs the debugger instead"));
                r.entries.push(e);
            }
        }
    }
}

fn scan_wmi(r: &mut ScanResult) {
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    use windows::Win32::System::Wmi::*;
    use windows::core::{BSTR, PCWSTR};
    tasks::com_init();
    unsafe {
        let Ok(loc): windows::core::Result<IWbemLocator> = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER) else { return };
        let Ok(svc) = loc.ConnectServer(&BSTR::from(r"ROOT\subscription"), &BSTR::new(), &BSTR::new(), &BSTR::new(), 0, &BSTR::new(), None) else { return };
        let Ok(en) = svc.ExecQuery(&BSTR::from("WQL"), &BSTR::from("SELECT * FROM __FilterToConsumerBinding"), WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY, None) else { return };
        loop {
            let mut objs = [None];
            let mut n = 0u32;
            let _ = en.Next(5000, &mut objs, &mut n);
            if n == 0 {
                break;
            }
            let Some(o) = objs[0].take() else { break };
            let get = |name: &str| -> String {
                let w = core::wide(name);
                let mut v = windows::Win32::System::Variant::VARIANT::default();
                if o.Get(PCWSTR(w.as_ptr()), 0, &mut v, None, None).is_ok() { BSTR::try_from(&v).map(|b| String::from_utf16_lossy(&b)).unwrap_or_default() } else { String::new() }
            };
            let consumer = get("Consumer");
            let filter = get("Filter");
            if consumer.is_empty() {
                continue;
            }
            let mut e = StartupEntry::new(SourceKind::Special, true, format!("wmi:{}", consumer.to_lowercase()), r"ROOT\subscription".into(), consumer.clone(),
                tf!("WMI 订阅 {}", "WMI subscription {}", short_wmi(&consumer)), format!("{consumer} <- {filter}"), t("WMI 永久订阅", "WMI permanent subscription").into());
            // SCM Event Log consumer ships with Windows.
            if consumer.contains("SCM Event Log Consumer") {
                e.tier = Tier::Windows;
            } else {
                e.warn(Health::Warning, t("恶意软件可能利用 WMI 永久订阅自动启动。请确认来源可信。", "Malware can use WMI subscriptions to start automatically. Make sure you trust the source."));
            }
            r.entries.push(e);
        }
    }
}

fn short_wmi(s: &str) -> String {
    s.rsplit(':').next().unwrap_or(s).to_string()
}

/// Lower-case program paths that are generic hosts (powershell, cmd...).
fn is_windows_item(e: &StartupEntry) -> bool {
    if e.kind == SourceKind::Task {
        return e.location.to_lowercase().starts_with(r"\microsoft\");
    }
    if e.tier == Tier::Windows {
        return true;
    }
    match &e.exe {
        Some(x) => core::is_under_windows(x) && (e.kind == SourceKind::Service || !core::procs::is_generic_host(x)),
        None => false,
    }
}

fn finish(e: &mut StartupEntry, opt: &ScanOptions) {
    if let Some(x) = e.exe.clone() {
        let x = expand_env(&x);
        e.file = match std::fs::metadata(&x) { Ok(_) => FileState::Present, Err(err) if err.kind() == std::io::ErrorKind::NotFound => FileState::Missing, Err(_) => FileState::Unknown };
        e.exe = Some(x.clone());
        if e.file == FileState::Present {
            let (company, sig) = facts::get(&x, opt.verify_signatures);
            e.publisher = company;
            e.signature = sig;
        } else if e.file == FileState::Missing && e.kind != SourceKind::Special {
            e.warn(Health::Error, t("找不到程序文件", "Program file not found"));
        }
    }
    if e.ambiguous_path {
        let sys_drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into()).to_lowercase();
        let on_sys = e.exe.as_deref().map(|x| x.to_lowercase().starts_with(&sys_drive)).unwrap_or(true);
        if on_sys { e.warn(Health::Info, t("路径包含空格，但未使用引号", "The path contains spaces but has no quotes")); } else { e.warn(Health::Warning, t("路径包含空格但未使用引号，且不在系统驱动器上，可能被其他程序冒用", "The path contains spaces, has no quotes and isn't on the system drive, so another program could take its place")); }
    }
    if e.state == NativeState::Unknown {
        e.warn(Health::Info, t("无法识别此项目的状态数据。", "The state of this item isn't recognized."));
    }
    // Capabilities.
    match e.kind {
        SourceKind::Run | SourceKind::StartupFolder => {
            e.can_toggle = true;
            e.needs_admin = e.machine;
            e.can_take_over = e.exe.as_deref().map_or(e.kind == SourceKind::StartupFolder, crate::takeover::startable);
            if !e.can_take_over {
                e.take_block = t("此启动项不是应用或脚本，只能由 Windows 打开。", "This entry isn't an app or a script. Only Windows can open it.").into();
            }
        }
        SourceKind::Task => {
            e.can_toggle = !e.location.to_lowercase().starts_with(r"\microsoft\");
            if !e.can_toggle {
                e.toggle_block = t("此任务由 Windows 管理。", "This task is managed by Windows.").into();
                e.take_block = e.toggle_block.clone();
            }
            if e.id == SELF_TASK_ID {
                (e.can_toggle, e.can_take_over) = (false, false);
                e.take_block = t("LogonLoom 用此任务运行启动计划。", "LogonLoom runs the startup plan with this task.").into();
                e.toggle_block = t("请在 LogonLoom 的“设置”中更改。", "Change this in LogonLoom Settings.").into();
            }
            e.needs_admin = e.can_toggle && tasks::write_refused(&e.location);
        }
        SourceKind::RunOnce => {
            e.toggle_block = t("此项目仅运行一次，为只读。", "This item runs only once and is read-only.").into();
            e.take_block = t("此项目仅运行一次。", "This item runs only once.").into();
        }
        SourceKind::Service => {
            e.can_toggle = !services::windows_exe(e.exe.as_deref());
            e.take_block = t("服务由 Windows 在后台启动，与登录无关。", "Windows starts services in the background, independent of sign-in.").into();
            e.needs_admin = e.can_toggle;
            if !e.can_toggle {
                e.toggle_block = t("此服务由 Windows 管理。", "This service is managed by Windows.").into();
            }
        }
        SourceKind::Special => {
            e.toggle_block = t("此项目为只读。", "This item is read-only.").into();
            e.take_block = e.toggle_block.clone();
        }
    }
    if e.state == NativeState::Unknown {
        // Unknown what it is now, so nothing to switch from.
        (e.can_toggle, e.can_take_over, e.needs_admin) = (false, false, false);
        e.toggle_block = t("无法识别此项目的状态数据。", "The state of this item isn't recognized.").into();
        e.take_block = e.toggle_block.clone();
    }
    // Tier.
    e.managed = opt.managed_origin_ids.iter().any(|m| m == &e.id);
    if opt.mine_ids.iter().any(|m| m == &e.id) || e.managed || e.id == SELF_TASK_ID {
        e.tier = Tier::Mine;
    } else if is_windows_item(e) {
        e.tier = Tier::Windows;
    }
    // (A task in the plan stays on: it is what starts the app.)
    if e.managed && e.kind != SourceKind::Task {
        if e.state == NativeState::Enabled {
            e.warn(Health::Warning, t("此应用由启动计划管理，但其 Windows 启动项已重新启用，可能会启动两次。", "Managed by the startup plan, but its Windows startup entry is on again. It might start twice."));
        }
    }
    e.fingerprint = e.raw_command.to_lowercase();
}
