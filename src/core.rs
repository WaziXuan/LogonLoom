//! Shared plumbing: paths, JSON files, logging, bilingual strings, command-line parsing,
//! session and process helpers.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use chrono::{DateTime, Local, TimeZone};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

// ---------------------------------------------------------------- i18n

static ENGLISH: AtomicBool = AtomicBool::new(false);

pub fn set_english(v: bool) {
    ENGLISH.store(v, Ordering::Relaxed);
}
pub fn english() -> bool {
    ENGLISH.load(Ordering::Relaxed)
}
/// Pick the Chinese or English text.
pub fn t<'a>(zh: &'a str, en: &'a str) -> &'a str {
    if english() { en } else { zh }
}
/// Bilingual `format!`: `tf!("中文{}", "English {}", x)`.
#[macro_export]
macro_rules! tf {
    ($zh:literal, $en:literal $(, $a:expr)* $(,)?) => {
        if $crate::core::english() { format!($en $(, $a)*) } else { format!($zh $(, $a)*) }
    };
}

// ---------------------------------------------------------------- paths

static ROOT: OnceLock<Mutex<PathBuf>> = OnceLock::new();

/// `LOGONLOOM_TEST=<folder>`: a copy with its own data, locks and tray, next to the real one and unseen by it.
pub fn test_dir() -> Option<PathBuf> {
    std::env::var_os("LOGONLOOM_TEST").filter(|d| !d.is_empty()).map(PathBuf::from)
}

/// Name of a lock or a window class of this copy.
pub fn own_name(name: &str) -> String {
    format!("{name}{}", if test_dir().is_some() { ".Test" } else { "" })
}

fn root_cell() -> &'static Mutex<PathBuf> {
    ROOT.get_or_init(|| {
        if let Some(d) = test_dir() {
            return Mutex::new(d);
        }
        // Unit tests stay out of the user's data.
        if cfg!(test) {
            return Mutex::new(std::env::temp_dir().join("LogonLoom-unit-tests"));
        }
        let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        Mutex::new(base.join("LogonLoom"))
    })
}

pub mod paths {
    use super::*;
    pub fn root() -> PathBuf {
        root_cell().lock().unwrap().clone()
    }
    /// Used by self-tests to work in a throwaway directory.
    pub fn set_root(p: PathBuf) {
        *root_cell().lock().unwrap() = p;
    }
    pub fn config() -> PathBuf { root().join("config.json") }
    pub fn managed() -> PathBuf { root().join("managed.json") }
    pub fn scripts() -> PathBuf { root().join("scripts.json") }
    pub fn scripts_state() -> PathBuf { root().join("scripts-state.json") }
    pub fn baseline() -> PathBuf { root().join("baseline.json") }
    pub fn history_dir() -> PathBuf { root().join("history") }
    pub fn sessions_dir() -> PathBuf { root().join("sessions") }
    pub fn logs_dir() -> PathBuf { root().join("logs") }
    pub fn changes() -> PathBuf { history_dir().join("changes.jsonl") }
    pub fn launches() -> PathBuf { history_dir().join(format!("launches-{}.jsonl", Local::now().format("%Y-%m"))) }
    pub fn exe() -> PathBuf { std::env::current_exe().unwrap_or_else(|_| PathBuf::from("logonloom.exe")) }
    pub fn ensure() {
        for d in [root(), history_dir(), sessions_dir(), logs_dir()] {
            let _ = fs::create_dir_all(d);
        }
    }
}

// ---------------------------------------------------------------- logging

static LOG_LOCK: Mutex<()> = Mutex::new(());

pub fn log(msg: impl AsRef<str>) {
    let _g = LOG_LOCK.lock();
    let dir = paths::logs_dir();
    let _ = fs::create_dir_all(&dir);
    let f = dir.join("app.log");
    if fs::metadata(&f).map(|m| m.len() > 2_000_000).unwrap_or(false) {
        let _ = fs::rename(&f, dir.join("app.log.old"));
    }
    if let Ok(mut fh) = OpenOptions::new().create(true).append(true).open(&f) {
        let _ = writeln!(fh, "{} [{}] {}", Local::now().format("%Y-%m-%d %H:%M:%S%.3f"), std::process::id(), msg.as_ref());
    }
}

// ---------------------------------------------------------------- JSON files

/// Load JSON, falling back to `<file>.bak`, then to `Default`.
pub fn load_json<T: DeserializeOwned + Default>(path: &Path) -> T {
    try_load_json(path).unwrap_or_else(|e| {
        log(&e);
        T::default()
    })
}

/// Like `load_json`, but a file that exists and cannot be read (with no good backup) is an error,
/// never silently an empty config. The backup (one version old) stands in only for a damaged or missing
/// file: one that merely cannot be opened right now must not be replaced by older settings.
pub fn try_load_json<T: DeserializeOwned + Default>(path: &Path) -> Result<T, String> {
    for n in 0.. {
        match File::open(path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                if n >= 10 {
                    return Err(crate::tf!("无法打开配置文件：{}", "Couldn't open the configuration file: {}", format!("{}: {e}", path.display())));
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            _ => break,
        }
    }
    let mut seen = false;
    let mut errs = vec![];
    for p in [path.to_path_buf(), bak(path)] {
        match fs::read_to_string(&p) {
            Ok(s) => {
                seen = true;
                match serde_json::from_str(&s) {
                    Ok(v) => {
                        if p != path {
                            log(format!("{} unreadable, using backup {}", path.display(), p.display()));
                        }
                        return Ok(v);
                    }
                    Err(e) => errs.push(format!("{}: {e}", p.display())),
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                seen = true;
                errs.push(format!("{}: {e}", p.display()));
            }
        }
    }
    if seen { Err(crate::tf!("无法读取配置文件：{}", "Couldn't read the configuration file: {}", errs.join("; "))) } else { Ok(T::default()) }
}

fn bak(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".bak");
    PathBuf::from(s)
}

/// Atomic save: write a unique temp file, flush, keep the previous good file as .bak, rename over.
pub fn save_json<T: Serialize + DeserializeOwned>(path: &Path, v: &T) -> std::io::Result<()> {
    use std::sync::atomic::AtomicU64;
    static N: AtomicU64 = AtomicU64::new(0);
    if let Some(d) = path.parent() {
        fs::create_dir_all(d)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}-{}.tmp", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let tmp = PathBuf::from(tmp);
    {
        let mut f = File::create(&tmp)?;
        f.write_all(serde_json::to_string_pretty(v)?.as_bytes())?;
        f.sync_all()?;
    }
    // Only a file that still loads as this type may become the backup; never copy a damaged file over a good one.
    if fs::read_to_string(path).ok().map(|s| serde_json::from_str::<T>(&s).is_ok()).unwrap_or(false) {
        // Through a temp file, so a crash here cannot damage the old backup.
        let mut t2 = tmp.as_os_str().to_owned();
        t2.push(".bak");
        let t2 = PathBuf::from(t2);
        if let Err(e) = fs::copy(path, &t2).and_then(|_| fs::rename(&t2, bak(path))) {
            log(format!("cannot update the backup of {}: {e}", path.display()));
            let _ = fs::remove_file(&t2);
        }
    }
    let r = fs::rename(&tmp, path);
    if r.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    r
}

/// Cross-process named mutex (per logon session), released on drop. Must be dropped on the thread that took it.
pub struct NamedLock(windows::Win32::Foundation::HANDLE);

impl NamedLock {
    pub fn acquire(name: &str, timeout: std::time::Duration) -> Result<NamedLock, String> {
        use windows::Win32::Foundation::{CloseHandle, WAIT_ABANDONED, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};
        let w = wide(&own_name(&format!("Local\\LogonLoom.{name}")));
        unsafe {
            let h = CreateMutexW(None, false, windows::core::PCWSTR(w.as_ptr())).map_err(|e| format!("lock {name}: {e}"))?;
            let r = WaitForSingleObject(h, timeout.as_millis().min(u32::MAX as u128 - 1) as u32);
            if r == WAIT_ABANDONED {
                // The previous holder died; half-done work is marked in managed.json and settled by `takeover::recover`.
                log(format!("lock {name} was abandoned by a process that died"));
            }
            if r == WAIT_OBJECT_0 || r == WAIT_ABANDONED {
                Ok(NamedLock(h))
            } else {
                let _ = CloseHandle(h);
                Err(crate::tf!("LogonLoom 正在处理其他操作，请稍后重试。（{}）", "LogonLoom is busy with another operation. Try again later. ({})", name))
            }
        }
    }
}

impl Drop for NamedLock {
    fn drop(&mut self) {
        unsafe {
            let _ = windows::Win32::System::Threading::ReleaseMutex(self.0);
            let _ = windows::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

static APPEND_LOCK: Mutex<()> = Mutex::new(());

/// Append one JSON line and flush to disk. Errors are returned so callers can refuse to proceed.
pub fn append_jsonl<T: Serialize>(path: &Path, v: &T) -> std::io::Result<()> {
    let _g = APPEND_LOCK.lock();
    if let Some(d) = path.parent() {
        fs::create_dir_all(d)?;
    }
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    let mut line = serde_json::to_string(v)?;
    line.push('\n');
    // A line cut short by a power failure must not take this one with it.
    if !ends_with_newline(path) {
        line.insert(0, '\n');
    }
    f.write_all(line.as_bytes())?;
    f.sync_all()
}

fn ends_with_newline(path: &Path) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let last = || -> std::io::Result<u8> {
        let mut f = File::open(path)?;
        f.seek(SeekFrom::End(-1))?;
        let mut b = [0u8];
        f.read_exact(&mut b)?;
        Ok(b[0])
    };
    // Empty or unreadable: nothing to separate from.
    last().map_or(true, |b| b == b'\n')
}

/// Every line that can be read; a damaged one hides nothing but itself.
pub fn read_jsonl<T: DeserializeOwned>(path: &Path) -> Vec<T> {
    let Ok(all) = fs::read(path) else { return vec![] };
    all.split(|b| *b == b'\n').filter_map(|l| serde_json::from_slice(l).ok()).collect()
}

// ---------------------------------------------------------------- settings

#[derive(Serialize, Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct AppConfig {
    pub schema_version: u32,
    pub english: bool,
    pub show_windows_items: bool,
    /// Entry ids the user marked as "mine".
    pub mine_ids: Vec<String>,
    pub notify_new_entries: bool,
    pub no_update_check: bool,
    /// Install a new version without asking, once nothing of LogonLoom is in use.
    pub auto_update: bool,
    pub notes: std::collections::BTreeMap<String, String>,
}

impl AppConfig {
    pub fn load() -> Self {
        if !paths::config().exists() {
            return AppConfig { schema_version: 1, notify_new_entries: true, ..Default::default() };
        }
        load_json(&paths::config())
    }
    /// Change one thing on the current file. An unreadable file is an error, not a reason to start from defaults.
    pub fn update(f: impl FnOnce(&mut AppConfig)) -> Result<AppConfig, String> {
        let _lock = NamedLock::acquire("Settings", std::time::Duration::from_secs(5))?;
        let mut c = if paths::config().exists() { try_load_json(&paths::config())? } else { Self::load() };
        f(&mut c);
        save_json(&paths::config(), &c).map_err(|e| e.to_string())?;
        Ok(c)
    }
    pub fn is_mine(&self, id: &str) -> bool {
        self.mine_ids.iter().any(|x| x == id)
    }
}

// ---------------------------------------------------------------- strings

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
pub fn from_wide(buf: &[u16]) -> String {
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

/// Expand %VAR% references.
pub fn expand_env(s: &str) -> String {
    use windows::Win32::System::Environment::ExpandEnvironmentStringsW;
    let w = wide(s);
    let mut buf = vec![0u16; 4096];
    let n = unsafe { ExpandEnvironmentStringsW(windows::core::PCWSTR(w.as_ptr()), Some(&mut buf)) } as usize;
    if n == 0 || n > buf.len() {
        return s.to_string();
    }
    from_wide(&buf)
}

pub fn quote(a: &str) -> String {
    if !a.is_empty() && !a.contains(' ') && !a.contains('"') { a.to_string() } else { format!("\"{}\"", a.replace('"', "\\\"")) }
}

pub fn system_dir() -> PathBuf {
    let win = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    win.join("System32")
}
pub fn windows_dir() -> PathBuf {
    std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
}
pub fn is_under_windows(p: &str) -> bool {
    let w = windows_dir().to_string_lossy().to_lowercase() + "\\";
    p.to_lowercase().starts_with(&w)
}

// ---------------------------------------------------------------- command lines

#[derive(Debug, Clone, PartialEq)]
pub struct ParsedCmd {
    pub exe: Option<String>,
    pub args: String,
    /// Unquoted path containing spaces: CreateProcess may pick a different file.
    pub ambiguous: bool,
}

/// Split a Windows command line into program and arguments, CreateProcess-style.
pub fn split_command(raw: &str, exists: &dyn Fn(&str) -> bool) -> ParsedCmd {
    let s = expand_env(raw.trim());
    if s.is_empty() {
        return ParsedCmd { exe: None, args: String::new(), ambiguous: false };
    }
    if let Some(rest) = s.strip_prefix('"') {
        return match rest.find('"') {
            Some(end) => ParsedCmd { exe: Some(with_exe(&rest[..end], exists)), args: rest[end + 1..].trim().to_string(), ambiguous: false },
            None => ParsedCmd { exe: Some(rest.to_string()), args: String::new(), ambiguous: false },
        };
    }
    let parts: Vec<&str> = s.split(' ').collect();
    for i in 1..=parts.len() {
        let cand = parts[..i].join(" ");
        let full = with_exe(&cand, exists);
        if exists(&full) {
            return ParsedCmd { exe: Some(full), args: parts[i..].join(" ").trim().to_string(), ambiguous: cand.contains(' ') };
        }
    }
    ParsedCmd { exe: Some(with_exe(parts[0], exists)), args: parts[1..].join(" ").trim().to_string(), ambiguous: false }
}

fn with_exe(p: &str, exists: &dyn Fn(&str) -> bool) -> String {
    if exists(p) {
        return p.to_string();
    }
    let has_ext = Path::new(p).extension().is_some();
    if !has_ext && exists(&format!("{p}.exe")) {
        return format!("{p}.exe");
    }
    if !p.contains('\\') && !p.contains('/') {
        let name = if has_ext { p.to_string() } else { format!("{p}.exe") };
        let sys = system_dir().join(&name);
        if exists(&sys.to_string_lossy()) {
            return sys.to_string_lossy().into_owned();
        }
    }
    p.to_string()
}

pub fn file_exists(p: &str) -> bool {
    Path::new(p).is_file()
}

// ---------------------------------------------------------------- time

pub fn filetime_to_local(ft: i64) -> Option<DateTime<Local>> {
    if ft <= 0 {
        return None;
    }
    // FILETIME: 100ns ticks since 1601-01-01 UTC.
    let unix_100ns = ft - 116_444_736_000_000_000;
    let secs = unix_100ns.div_euclid(10_000_000);
    let nanos = (unix_100ns.rem_euclid(10_000_000) * 100) as u32;
    Local.timestamp_opt(secs, nanos).single()
}

pub fn local_to_filetime(t: DateTime<Local>) -> i64 {
    let utc = t.timestamp() * 10_000_000 + (t.timestamp_subsec_nanos() / 100) as i64;
    utc + 116_444_736_000_000_000
}

// ---------------------------------------------------------------- session / processes

pub mod session {
    use super::*;
    use windows::Win32::System::RemoteDesktop::{WTSFreeMemory, WTSQuerySessionInformationW, WTSINFOW, WTSSessionInfo, WTS_CURRENT_SERVER_HANDLE};
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows::Win32::System::Threading::GetCurrentProcessId;

    pub fn current_id() -> u32 {
        let mut sid = 0u32;
        unsafe {
            let _ = ProcessIdToSessionId(GetCurrentProcessId(), &mut sid);
        }
        sid
    }

    /// Logon time of this interactive session.
    pub fn logon_time() -> Option<DateTime<Local>> {
        unsafe {
            let mut buf = windows::core::PWSTR::null();
            let mut bytes = 0u32;
            if WTSQuerySessionInformationW(Some(WTS_CURRENT_SERVER_HANDLE), current_id(), WTSSessionInfo, &mut buf, &mut bytes).is_err() {
                return None;
            }
            let info = &*(buf.0 as *const WTSINFOW);
            let t = filetime_to_local(info.LogonTime);
            WTSFreeMemory(buf.0 as _);
            t
        }
    }

    pub fn boot_time() -> DateTime<Local> {
        let up = unsafe { windows::Win32::System::SystemInformation::GetTickCount64() };
        Local::now() - chrono::Duration::milliseconds(up as i64)
    }

    /// DOMAIN\user of this process, from its token: over SSH the environment names another domain.
    pub fn user_name() -> String {
        token_sid().and_then(|s| account_of(&s)).unwrap_or_else(|| format!("{}\\{}", std::env::var("USERDOMAIN").unwrap_or_default(), std::env::var("USERNAME").unwrap_or_default()))
    }

    pub fn token_sid() -> Option<Vec<u8>> {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::Security::{GetLengthSid, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        unsafe {
            let mut tok = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).ok()?;
            // u64: aligned for the structure at its start.
            let mut buf = [0u64; 64];
            let mut n = 0;
            let r = GetTokenInformation(tok, TokenUser, Some(buf.as_mut_ptr() as _), 512, &mut n);
            let _ = CloseHandle(tok);
            r.ok()?;
            let sid = (*(buf.as_ptr() as *const TOKEN_USER)).User.Sid;
            Some(std::slice::from_raw_parts(sid.0 as *const u8, GetLengthSid(sid) as usize).to_vec())
        }
    }

    fn account_of(sid: &[u8]) -> Option<String> {
        use windows::Win32::Security::{LookupAccountSidW, PSID, SID_NAME_USE};
        use windows::core::{PCWSTR, PWSTR};
        let (mut name, mut dom) = ([0u16; 256], [0u16; 256]);
        let (mut n, mut d, mut kind) = (256u32, 256u32, SID_NAME_USE::default());
        unsafe { LookupAccountSidW(PCWSTR::null(), PSID(sid.as_ptr() as _), Some(PWSTR(name.as_mut_ptr())), &mut n, Some(PWSTR(dom.as_mut_ptr())), &mut d, &mut kind) }.ok()?;
        Some(format!("{}\\{}", from_wide(&dom), from_wide(&name)))
    }

    /// The account a task names ("user", "PC\user"); None when Windows cannot tell.
    pub fn sid_of(account: &str) -> Option<Vec<u8>> {
        use windows::Win32::Security::{GetLengthSid, LookupAccountNameW, PSID, SID_NAME_USE};
        use windows::core::{PCWSTR, PWSTR};
        let w = wide(account);
        let mut sid = [0u64; 16];
        let mut dom = [0u16; 256];
        let (mut n, mut d, mut kind) = (128u32, 256u32, SID_NAME_USE::default());
        let p = PSID(sid.as_mut_ptr() as _);
        unsafe {
            LookupAccountNameW(PCWSTR::null(), PCWSTR(w.as_ptr()), Some(p), &mut n, Some(PWSTR(dom.as_mut_ptr())), &mut d, &mut kind).ok()?;
            Some(std::slice::from_raw_parts(sid.as_ptr() as *const u8, GetLengthSid(p) as usize).to_vec())
        }
    }
}

pub mod procs {
    use super::*;
    use windows::Wdk::System::SystemInformation::{NtQuerySystemInformation, SystemProcessInformation};
    use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, FILETIME, STATUS_INFO_LENGTH_MISMATCH};
    use windows::Win32::System::WindowsProgramming::SYSTEM_PROCESS_INFORMATION;
    use windows::Win32::System::Threading::{GetProcessTimes, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};

    #[derive(Debug, Clone)]
    pub struct Proc {
        pub pid: u32,
        pub ppid: u32,
        pub create_time: i64,
        pub name: String,
        pub path: Option<String>,
    }

    pub fn image_path(pid: u32) -> Option<String> {
        open_path(pid).ok()
    }

    fn open_path(pid: u32) -> windows::core::Result<String> {
        use windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
            let mut cap = 1024usize;
            let res = loop {
                let mut buf = vec![0u16; cap];
                let mut n = buf.len() as u32;
                match QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut n) {
                    Ok(()) => break Ok(String::from_utf16_lossy(&buf[..n as usize])),
                    Err(e) if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() && cap < 32_768 => {
                        cap = (cap * 2).min(32_768);
                    }
                    Err(e) => break Err(e),
                }
            };
            let _ = CloseHandle(h);
            res
        }
    }

    pub fn start_time(pid: u32) -> Option<DateTime<Local>> {
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
            let r = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u);
            let _ = CloseHandle(h);
            r.ok()?;
            filetime_to_local(((c.dwHighDateTime as i64) << 32) | c.dwLowDateTime as i64)
        }
    }

    /// Processes in the current session.
    pub fn in_session() -> Vec<Proc> {
        let mut v = in_session_checked().unwrap_or_default();
        for p in v.iter_mut() {
            p.path = image_path(p.pid);
        }
        v
    }

    /// Processes in the current session, paths not filled in (cheap).
    /// The system's own list names the session of every process. `ProcessIdToSessionId` refuses to for
    /// services, so an app whose service has the same exe name (Everything, RustDesk) looked undecidable.
    pub fn in_session_checked() -> Result<Vec<Proc>, String> {
        let sid = session::current_id();
        let mut size = 1usize << 20;
        let spi_size = std::mem::size_of::<SYSTEM_PROCESS_INFORMATION>();
        let spi_align = std::mem::align_of::<SYSTEM_PROCESS_INFORMATION>();
        for _ in 0..8 {
            // Round UP to whole u64 slots so the backing allocation is ALWAYS >= the length passed to NT.
            let mut buf = vec![0u64; size.div_ceil(8)];
            let buf_bytes = buf.len() * 8;
            let Ok(buf_len_u32) = u32::try_from(buf_bytes) else {
                return Err("process list buffer too large".into());
            };
            let mut need = 0u32;
            let r = unsafe { NtQuerySystemInformation(SystemProcessInformation, buf.as_mut_ptr() as _, buf_len_u32, &mut need) };
            if r == STATUS_INFO_LENGTH_MISMATCH {
                // More processes may start before the next try.
                size = (need as usize).max(buf_bytes).saturating_add(256 << 10);
                continue;
            }
            r.ok().map_err(|e| format!("process list: {e}"))?;
            let valid_bytes = if need > 0 { (need as usize).min(buf_bytes) } else { buf_bytes };
            let base_ptr = buf.as_ptr() as *const u8;
            let base_addr = base_ptr as usize;
            let end_addr = base_addr.checked_add(valid_bytes).ok_or("process list address overflow")?;
            let mut out = vec![];
            let mut at = 0usize;
            loop {
                if at % spi_align != 0 {
                    return Err("process list entry misaligned".into());
                }
                if at.checked_add(spi_size).is_none_or(|end| end > valid_bytes) {
                    return Err("process list cut short".into());
                }
                // SAFETY: `at` is aligned to `align_of::<SYSTEM_PROCESS_INFORMATION>()` and `at + spi_size <= valid_bytes <= buf_bytes`.
                let e = unsafe { &*(base_ptr.add(at) as *const SYSTEM_PROCESS_INFORMATION) };
                if e.SessionId == sid && !e.ImageName.Buffer.is_null() {
                    let img_addr = e.ImageName.Buffer.0 as usize;
                    let img_bytes = e.ImageName.Length as usize;
                    if img_addr % 2 != 0
                        || img_bytes % 2 != 0
                        || img_addr < base_addr
                        || img_addr.checked_add(img_bytes).is_none_or(|e_end| e_end > end_addr)
                    {
                        return Err("process list image name out of bounds".into());
                    }
                    // SAFETY: aligned to 2 bytes, even byte length, and strictly inside `[base_addr, end_addr)`.
                    let name = unsafe { std::slice::from_raw_parts(e.ImageName.Buffer.0, img_bytes / 2) };
                    // In Windows SYSTEM_PROCESS_INFORMATION (winternl.h / ntddk.h):
                    // - CreateTime (LARGE_INTEGER, 100ns FILETIME ticks) sits at byte offset 0x20 == Reserved1[24..32].
                    // - InheritedFromUniqueProcessId (HANDLE) sits immediately after UniqueProcessId == Reserved2.
                    let create_time = i64::from_le_bytes(e.Reserved1[24..32].try_into().unwrap());
                    let ppid = e.Reserved2 as usize as u32;
                    out.push(Proc {
                        pid: e.UniqueProcessId.0 as usize as u32,
                        ppid,
                        create_time,
                        name: String::from_utf16_lossy(name),
                        path: None,
                    });
                }
                if e.NextEntryOffset == 0 {
                    return Ok(out);
                }
                at = at.checked_add(e.NextEntryOffset as usize).ok_or("process list offset overflow")?;
            }
        }
        Err("process list keeps growing".into())
    }

    /// Generic hosts whose name alone never proves a target is running.
    pub const GENERIC_HOSTS: &[&str] = &[
        "powershell.exe", "pwsh.exe", "cmd.exe", "conhost.exe", "wscript.exe", "cscript.exe", "node.exe", "python.exe", "pythonw.exe",
        "py.exe", "rundll32.exe", "mshta.exe", "java.exe", "javaw.exe", "dotnet.exe", "explorer.exe", "svchost.exe",
    ];

    pub fn is_generic_host(exe: &str) -> bool {
        let trimmed = exe.trim().trim_matches('"').trim().trim_end_matches(['\\', '/']);
        let mut f = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).trim().to_lowercase();
        if f.is_empty() {
            return false;
        }
        if !f.ends_with(".exe") {
            f.push_str(".exe");
        }
        GENERIC_HOSTS.contains(&f.as_str())
    }

    /// Match by full path (preferred) or by exe file name.
    pub fn find_running(m: &str) -> Option<Proc> {
        find_running_checked(m).ok().flatten()
    }

    /// Like `find_running`, but "could not tell" is an error, never "not running":
    /// a failed snapshot, or a process with the right file name whose path cannot be read.
    /// A process this user may not even look at belongs to another account (RustDesk's service keeps a
    /// SYSTEM helper in the user's session): for a path that is not the user's app, so it does not count.
    pub fn find_running_checked(m: &str) -> Result<Option<Proc>, String> {
        let m = expand_env(m.trim().trim_matches('"'));
        if m.is_empty() {
            return Ok(None);
        }
        let is_path = m.contains(['\\', '/']);
        let want_path = normalize(&m);
        // From the long form, so an 8.3 file name still finds the process.
        let want_name = Path::new(if is_path { &want_path } else { &m }).file_name().map(|x| x.to_string_lossy().to_lowercase()).unwrap_or_default();
        let want_name = if want_name.ends_with(".exe") { want_name } else { format!("{want_name}.exe") };
        let mut unknown = None;
        for mut p in in_session_checked()? {
            if p.name.to_lowercase() != want_name {
                continue;
            }
            let path = open_path(p.pid);
            if !is_path {
                p.path = path.ok();
                return Ok(Some(p));
            }
            match path {
                Ok(x) if normalize(&x) == want_path => {
                    p.path = Some(x);
                    return Ok(Some(p));
                }
                Ok(_) => {}
                // Another account's, or it has ended since.
                Err(e) if [ERROR_ACCESS_DENIED.to_hresult(), ERROR_INVALID_PARAMETER.to_hresult()].contains(&e.code()) => {}
                Err(_) => unknown = Some(p.pid),
            }
        }
        match unknown {
            Some(pid) => Err(crate::tf!("无法读取同名进程（PID {}）的路径", "Couldn't read the path of a process with this name (PID {})", pid)),
            None => Ok(None),
        }
    }

    /// Lower-case long-path form, so 8.3 short names and slashes compare equal.
    pub fn normalize(p: &str) -> String {
        use windows::Win32::Storage::FileSystem::GetLongPathNameW;
        let w = wide(p);
        let mut buf = vec![0u16; 1024];
        let mut n = unsafe { GetLongPathNameW(windows::core::PCWSTR(w.as_ptr()), Some(&mut buf)) } as usize;
        if n >= buf.len() && n <= 32_768 {
            buf.resize(n, 0);
            n = unsafe { GetLongPathNameW(windows::core::PCWSTR(w.as_ptr()), Some(&mut buf)) } as usize;
        }
        let s = if n > 0 && n < buf.len() { String::from_utf16_lossy(&buf[..n]) } else { p.to_string() };
        s.replace('/', "\\").to_lowercase()
    }
}

/// Identifies the build this process runs. Read once, so `main` asks first thing, before an update can swap the file.
pub fn build_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(disk_build_id)
}

/// The build that the next start would run.
pub fn disk_build_id() -> String {
    let m = fs::metadata(paths::exe()).ok();
    let t = m.as_ref().and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
    format!("{t:x}-{:x}", m.map(|m| m.len()).unwrap_or(0))
}

/// Say "at work" for as long as this process lives; others look with `tray::lock_held`.
pub fn hold(name: &str) {
    use windows::Win32::System::Threading::CreateMutexW;
    let w = wide(&own_name(&format!("Local\\LogonLoom.{name}")));
    // HANDLE has no Drop: it is closed when the process ends.
    let _ = unsafe { CreateMutexW(None, false, windows::core::PCWSTR(w.as_ptr())) };
}

/// Attach to the parent console (for CLI modes of a GUI-subsystem exe).
pub fn attach_console() {
    unsafe {
        let _ = windows::Win32::System::Console::AttachConsole(windows::Win32::System::Console::ATTACH_PARENT_PROCESS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_damaged_line_hides_nothing_else() {
        let f = std::env::temp_dir().join(format!("LogonLoom-jsonl-{}.jsonl", std::process::id()));
        // A line cut short in the middle of a character, as a power cut leaves it.
        fs::write(&f, b"1\n\"\xe4\xbd\n2\n\"half").unwrap();
        append_jsonl(&f, &3).unwrap();
        append_jsonl(&f, &4).unwrap();
        let v: Vec<i32> = read_jsonl(&f);
        fs::remove_file(&f).unwrap();
        assert_eq!(v, [1, 2, 3, 4]);
    }

    #[test]
    fn this_user() {
        let (sid, name) = (session::token_sid().unwrap(), session::user_name());
        assert_eq!(session::sid_of(&name), Some(sid), "{name}");
        assert_eq!(session::sid_of("no such account"), None);
    }

    #[test]
    fn a_path_with_slashes_is_a_path() {
        // Another program of the same name does not count.
        let me = std::env::current_exe().unwrap();
        let name = me.file_name().unwrap().to_string_lossy().to_string();
        assert!(procs::find_running(&me.to_string_lossy().replace('\\', "/")).is_some());
        assert!(procs::find_running(&format!("C:/Nowhere/{name}")).is_none());
    }

    #[test]
    fn processes_of_windows_are_not_the_users_app() {
        // services.exe runs in session 0; winlogon.exe runs as SYSTEM in the user's own session.
        let dir = expand_env(r"%SystemRoot%\System32");
        assert!(matches!(procs::find_running_checked(&format!(r"{dir}\services.exe")), Ok(None)));
        if !crate::elevate::is_elevated() {
            assert!(matches!(procs::find_running_checked(&format!(r"{dir}\winlogon.exe")), Ok(None)));
        }
        let all = procs::in_session_checked().unwrap();
        assert!(all.iter().any(|p| p.pid == std::process::id()));
        assert!(all.iter().all(|p| !p.name.eq_ignore_ascii_case("services.exe")));
    }

    #[test]
    fn in_session_checked_extracts_exact_ppid_and_create_time() {
        use windows::Win32::Foundation::{CloseHandle, FILETIME};
        use windows::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

        let my_pid = std::process::id();
        let all = procs::in_session_checked().unwrap();
        let me = all.iter().find(|p| p.pid == my_pid).expect("current process missing from session list");

        // Cross-check CreateTime against GetProcessTimes(GetCurrentProcess()).
        let mut c = FILETIME::default();
        let mut e = FILETIME::default();
        let mut k = FILETIME::default();
        let mut u = FILETIME::default();
        unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u).unwrap() };
        let expected_ct = ((c.dwHighDateTime as i64) << 32) | (c.dwLowDateTime as i64);
        assert_eq!(me.create_time, expected_ct, "SYSTEM_PROCESS_INFORMATION CreateTime mismatch");
        assert!(me.create_time > 0);

        // Cross-check InheritedFromUniqueProcessId against ToolHelp32 th32ParentProcessID.
        let expected_ppid = unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).unwrap();
            let mut pe = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut found = None;
            if Process32FirstW(snap, &mut pe).is_ok() {
                loop {
                    if pe.th32ProcessID == my_pid {
                        found = Some(pe.th32ParentProcessID);
                        break;
                    }
                    if Process32NextW(snap, &mut pe).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snap);
            found.expect("current process missing from ToolHelp32 snapshot")
        };
        assert_eq!(me.ppid, expected_ppid, "SYSTEM_PROCESS_INFORMATION ppid mismatch");
        assert!(me.ppid > 0);
    }
}

pub fn new_id() -> String {
    use std::sync::atomic::AtomicU64;
    static C: AtomicU64 = AtomicU64::new(0);
    let n = C.fetch_add(1, Ordering::Relaxed);
    let t = Local::now().timestamp_nanos_opt().unwrap_or_default() as u64;
    // splitmix64 over time, pid and a counter: unique and evenly spread, so any prefix is usable.
    let mut z = t ^ ((std::process::id() as u64) << 40) ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    format!("{z:016x}")
}
