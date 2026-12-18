//! Updates from GitHub Releases: look, download, verify, swap the file. Restarting is up to the window.
//! Nothing is sent but the request itself, and nothing is downloaded before the user says so, once or for good
//! (`auto_update` in the settings).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

use crate::core::{self, load_json, paths, save_json, t, try_load_json, NamedLock};
use crate::tf;

const API: &str = "https://api.github.com/repos/WaziXuan/LogonLoom/releases/latest";
const FILES: &str = "https://github.com/WaziXuan/LogonLoom/releases/download/";
pub const PAGE: &str = "https://github.com/WaziXuan/LogonLoom/releases";
const ASSET: &str = "logonloom.exe";
const MAX_SIZE: u64 = 100 << 20;

#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
#[serde(default)]
pub struct Release {
    pub version: String,
    pub notes: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
}

/// update.json: shared by the tray, which looks once a day, and the window.
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
#[serde(default)]
pub struct Status {
    pub checked: Option<DateTime<Local>>,
    pub latest: Option<Release>,
    /// Versions the user was told about, or does not want to hear of.
    pub notified: String,
    pub skipped: String,
    /// Set by an update, so the first window after it can say so.
    pub updated_from: String,
    /// The version an automatic update brought, so the tray can say so once.
    pub quiet: String,
    /// A version that was installed by itself and did not start: not tried again without the user.
    pub failed: String,
}

fn file() -> std::path::PathBuf {
    paths::root().join("update.json")
}

impl Status {
    pub fn load() -> Status {
        if file().exists() { load_json(&file()) } else { Status::default() }
    }
    pub fn change(f: impl FnOnce(&mut Status)) -> Result<Status, String> {
        let _lock = NamedLock::acquire("Update", Duration::from_secs(5))?;
        let mut s: Status = if file().exists() { try_load_json(&file()).unwrap_or_default() } else { Status::default() };
        f(&mut s);
        save_json(&file(), &s).map_err(|e| e.to_string())?;
        Ok(s)
    }
    pub fn available(&self) -> Option<&Release> {
        self.latest.as_ref().filter(|r| newer(&r.version, crate::VERSION))
    }
    /// Worth pointing out by itself, that is, not skipped.
    pub fn offered(&self) -> Option<&Release> {
        self.available().filter(|r| r.version != self.skipped)
    }
    /// May be installed without asking (when that is turned on).
    pub fn automatic(&self) -> Option<&Release> {
        self.offered().filter(|r| r.version != self.failed)
    }
}

/// Plain `1.2.3` only: a pre-release is never offered.
fn parse(v: &str) -> Option<[u32; 3]> {
    let n: Vec<u32> = v.trim().trim_start_matches('v').split('.').map(|x| x.parse().ok()).collect::<Option<_>>()?;
    n.try_into().ok()
}

pub fn newer(a: &str, b: &str) -> bool {
    matches!((parse(a), parse(b)), (Some(a), Some(b)) if a > b)
}

/// Release notes hold a part per language under "## 中文" and "## English"; without these, all of it.
pub fn notes_for(notes: &str, english: bool) -> String {
    let (own, other) = if english { ("## english", "## 中文") } else { ("## 中文", "## english") };
    let is = |l: &str, h: &str| l.trim().to_lowercase() == h;
    if !notes.lines().any(|l| is(l, own)) {
        return notes.trim().to_string();
    }
    notes.lines().skip_while(|l| !is(l, own)).skip(1).take_while(|l| !is(l, other)).collect::<Vec<_>>().join("\n").trim().to_string()
}

/// (where to ask, what a download address must start with). Tests bring their own server.
fn source() -> (String, String) {
    match core::test_dir().and_then(|d| std::fs::read_to_string(d.join("update-url.txt")).ok()) {
        Some(u) => (format!("{}latest", u.trim()), u.trim().to_string()),
        None => (API.into(), FILES.into()),
    }
}

/// The proxy set in Windows, if any. Others (a TUN, a router) need nothing from us.
fn system_proxy() -> Option<ureq::Proxy> {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};
    let k = RegKey::predef(HKEY_CURRENT_USER).open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings").ok()?;
    if k.get_value::<u32, _>("ProxyEnable").ok()? == 0 {
        return None;
    }
    let s: String = k.get_value("ProxyServer").ok()?;
    // Either one address, or "http=a:1;https=b:2".
    let one = if s.contains('=') { s.split(';').find_map(|p| p.trim().strip_prefix("https="))?.to_string() } else { s };
    ureq::Proxy::new(&if one.contains("://") { one } else { format!("http://{one}") }).ok()
}

fn agent(proxy: Option<ureq::Proxy>, total: Duration) -> ureq::Agent {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    ureq::Agent::config_builder()
        .proxy(proxy)
        .timeout_global(Some(total))
        .timeout_connect(Some(Duration::from_secs(10)))
        .http_status_as_error(false)
        .user_agent("LogonLoom")
        .tls_config(TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier).build())
        .build()
        .into()
}

fn get(url: &str, total: Duration) -> Result<ureq::http::Response<ureq::Body>, String> {
    let offline = |e: ureq::Error| {
        core::log(format!("update: {url}: {e}"));
        t("无法连接到 GitHub。请检查网络连接，然后重试。", "Couldn't connect to GitHub. Check your connection and try again.").to_string()
    };
    if core::test_dir().is_none()
        && let Some(p) = system_proxy()
        && let Ok(r) = agent(Some(p), total).get(url).call()
    {
        return Ok(r);
    }
    agent(None, total).get(url).call().map_err(offline)
}

fn read_release(body: &str, files: &str) -> Result<Option<Release>, String> {
    let odd = || t("无法读取更新信息。请稍后重试。", "Couldn't read the update information. Try again later.").to_string();
    let v: serde_json::Value = serde_json::from_str(body).map_err(|_| odd())?;
    let tag = v["tag_name"].as_str().ok_or_else(odd)?;
    if parse(tag).is_none() {
        return Ok(None);
    }
    // A release whose file is still being uploaded, or has no checksum, does not count yet.
    let Some(a) = v["assets"].as_array().into_iter().flatten().find(|a| a["name"] == ASSET) else { return Ok(None) };
    let r = Release {
        version: tag.trim_start_matches('v').to_string(),
        notes: v["body"].as_str().unwrap_or("").replace('\r', ""),
        url: a["browser_download_url"].as_str().unwrap_or("").to_string(),
        size: a["size"].as_u64().unwrap_or(0),
        sha256: a["digest"].as_str().and_then(|d| d.strip_prefix("sha256:")).unwrap_or("").to_lowercase(),
    };
    Ok((r.url.starts_with(files) && r.sha256.len() == 64 && r.size > 0 && r.size <= MAX_SIZE).then_some(r))
}

/// Ask GitHub for the newest release and remember the answer.
pub fn check() -> Result<Status, String> {
    let (api, files) = source();
    let mut resp = get(&api, Duration::from_secs(20))?;
    let latest = match resp.status().as_u16() {
        200 => read_release(&resp.body_mut().with_config().limit(1 << 20).read_to_string().map_err(|e| e.to_string())?, &files)?,
        // No release yet.
        404 => None,
        c => return Err(tf!("GitHub 暂时无法提供更新信息（{}）。请稍后重试。", "GitHub couldn't provide update information ({}). Try again later.", c)),
    };
    Status::change(|s| {
        s.checked = Some(Local::now());
        s.latest = latest;
    })
}

#[derive(Default)]
pub struct Progress {
    pub done: AtomicU64,
    pub cancel: AtomicBool,
    /// Past the point where it can be cancelled.
    pub installing: AtomicBool,
}

pub const CANCELLED: &str = "cancelled";

fn download(r: &Release, p: &Progress) -> Result<Vec<u8>, String> {
    let cut = || t("下载中断。请重试。", "The download was interrupted. Try again.").to_string();
    let mut resp = get(&r.url, Duration::from_secs(20 * 60))?;
    if resp.status().as_u16() != 200 {
        return Err(tf!("无法下载更新（{}）。请稍后重试。", "Couldn't download the update ({}). Try again later.", resp.status().as_u16()));
    }
    let mut body = resp.body_mut().with_config().limit(r.size + 1).reader();
    let (mut all, mut buf) = (Vec::with_capacity(r.size as usize), vec![0u8; 64 * 1024]);
    loop {
        if p.cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        match body.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => all.extend_from_slice(&buf[..n]),
            Err(e) => {
                core::log(format!("update: download: {e}"));
                return Err(cut());
            }
        }
        p.done.store(all.len() as u64, Ordering::Relaxed);
    }
    if (all.len() as u64) < r.size {
        return Err(cut());
    }
    Ok(all)
}

pub fn sha256(data: &[u8]) -> Result<String, String> {
    use windows::Win32::Security::Cryptography::{BCryptHash, BCRYPT_SHA256_ALG_HANDLE};
    let mut out = [0u8; 32];
    unsafe { BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut out) }.ok().map_err(|e| e.to_string())?;
    Ok(out.iter().map(|b| format!("{b:02x}")).collect())
}

/// Does this file start here, and is it the version it was announced as?
fn says_version(exe: &Path) -> Option<String> {
    use std::os::windows::process::CommandExt;
    let mut c = std::process::Command::new(exe).arg("--version").stdout(std::process::Stdio::piped()).creation_flags(0x0800_0000).spawn().ok()?;
    for _ in 0..100 {
        if c.try_wait().ok()?.is_some() {
            let mut s = String::new();
            c.stdout.take()?.read_to_string(&mut s).ok()?;
            return Some(s.trim().to_string());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = c.kill();
    None
}

/// Put `new` in the place of `exe`, which becomes `aside`. Whatever happens, there is a file at `exe` afterwards.
fn replace(exe: &Path, new: &Path, aside: &Path) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{ReplaceFileW, REPLACE_FILE_FLAGS};
    let (a, b, c) = (core::wide(&exe.to_string_lossy()), core::wide(&new.to_string_lossy()), core::wide(&aside.to_string_lossy()));
    // A virus scanner or a backup may be reading the file just now: that passes.
    let busy = windows::Win32::Foundation::ERROR_SHARING_VIOLATION.to_hresult();
    for n in 0.. {
        match unsafe { ReplaceFileW(PCWSTR(a.as_ptr()), PCWSTR(b.as_ptr()), PCWSTR(c.as_ptr()), REPLACE_FILE_FLAGS(0), None, None) } {
            Ok(()) => break,
            Err(e) => {
                // Windows may give up half-way, with the old file already moved aside.
                for _ in 0..40 {
                    if exe.exists() || std::fs::rename(aside, exe).is_ok() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
                // Better the new version than none.
                if !exe.exists() && std::fs::copy(new, exe).is_err() {
                    return Err(format!("{e} ({})", aside.display()));
                }
                if e.code() != busy || n >= 40 {
                    return Err(e.to_string());
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    }
    Ok(())
}

/// Swap the exe in one step. A running one simply goes on from the file it was moved to, which is returned.
fn swap(exe: &Path, data: &[u8], version: &str) -> Result<PathBuf, String> {
    // A name of its own: scripts/update.ps1 may be at work too. `clean_up` knows both.
    let (new, old) = (exe.with_file_name(format!("logonloom.old-new-{}.exe", std::process::id())), exe.with_file_name(format!("logonloom.old-{}.exe", Local::now().format("%Y%m%d%H%M%S"))));
    let cannot = |e: &dyn std::fmt::Display| tf!("无法替换程序文件。{}", "Couldn't replace the app file. {}", e);
    let r = (|| {
        let mut f = std::fs::File::create(&new).map_err(|e| cannot(&e))?;
        f.write_all(data).and_then(|_| f.sync_all()).map_err(|e| cannot(&e))?;
        drop(f);
        let says = says_version(&new);
        if says.as_deref() != Some(version) {
            core::log(format!("update: the new file says {says:?}, not {version}"));
            return Err(t("新版本无法在此电脑上运行，未作任何更改。", "The new version can't run on this PC. Nothing was changed.").to_string());
        }
        replace(exe, &new, &old).map_err(|e| cannot(&e))
    })();
    // (With no file in place, every copy that is left is worth keeping.)
    if r.is_err() && exe.exists() {
        let _ = std::fs::remove_file(&new);
    }
    r.map(|_| old)
}

/// Download, verify, replace. The old version keeps running until it is restarted.
pub fn install(r: &Release, p: &Progress) -> Result<(), String> {
    let _ = install_to(&paths::exe(), r, p, || true)?;
    core::log(format!("update: {} -> {}", crate::VERSION, r.version));
    let _ = Status::change(|s| s.updated_from = crate::VERSION.into());
    Ok(())
}

/// Where this process's own file is, when another version has taken its place.
fn moved_aside() -> Option<PathBuf> {
    own_file(std::process::id())
}

/// The same for another process of ours.
pub fn own_file(pid: u32) -> Option<PathBuf> {
    let here = core::procs::image_path(pid)?;
    (core::procs::normalize(&here) != core::procs::normalize(&paths::exe().to_string_lossy())).then(|| here.into())
}

/// Where the version before it is now; `None` when nothing is known of one. `still`: asked once more right
/// before the swap, as the download can take minutes.
pub fn install_to(exe: &Path, r: &Release, p: &Progress, still: impl Fn() -> bool) -> Result<Option<PathBuf>, String> {
    let _one = NamedLock::acquire("Install", Duration::from_millis(0))?;
    // Already swapped (by another way), perhaps for something newer yet: only the restart is left.
    if says_version(exe).is_some_and(|v| v == r.version || newer(&v, &r.version)) {
        return Ok(moved_aside());
    }
    let data = download(r, p)?;
    if sha256(&data)? != r.sha256 {
        return Err(t("下载的文件未通过校验，未作任何更改。请重试。", "The downloaded file didn't pass verification. Nothing was changed. Try again.").into());
    }
    // In this order: whoever cancels looks at `installing` afterwards, so one of the two always sees the other.
    p.installing.store(true, Ordering::SeqCst);
    if p.cancel.load(Ordering::SeqCst) || !still() {
        return Err(CANCELLED.into());
    }
    // Something newer may have been put there during the download.
    if says_version(exe).is_some_and(|v| newer(&v, &r.version)) {
        return Ok(moved_aside());
    }
    swap(exe, &data, &r.version).map(Some)
}

/// A version put in place without asking: the tray hands over to it, or goes back to `old`.
pub struct Swapped {
    pub version: String,
    pub old: Option<PathBuf>,
}

/// Ask again first (a release may have been withdrawn since), then install. `None`: nothing to install any more.
fn install_unasked() -> Result<Option<Swapped>, String> {
    let s = check()?;
    let Some(r) = s.automatic() else { return Ok(None) };
    let wanted = || {
        let c = core::AppConfig::load();
        c.auto_update && !c.no_update_check && Status::load().automatic().is_some_and(|x| x.version == r.version)
    };
    let old = match install_to(&paths::exe(), r, &Progress::default(), wanted) {
        Err(e) if e == CANCELLED => return Ok(None),
        x => x?,
    };
    core::log(format!("update: {} -> {} (automatic)", crate::VERSION, r.version));
    let v = r.version.clone();
    let _ = Status::change(|s| {
        s.updated_from = crate::VERSION.into();
        s.quiet = v;
    });
    Ok(Some(Swapped { version: r.version.clone(), old }))
}

/// For a restart the user asked for: the build on disk does not start, so the one that ran until now takes its
/// place again: that of the tray (`tray`), or else of this process. False when both are that very file.
pub fn back_to_own(tray: Option<PathBuf>) -> Result<bool, String> {
    let Some(old) = tray.filter(|p| p.is_file()).or_else(moved_aside) else { return Ok(false) };
    roll_back(&Swapped { version: says_version(&paths::exe()).unwrap_or_default(), old: Some(old) }).map(|_| true)
}

/// The new version did not start: the one before it takes its place again.
pub fn roll_back(u: &Swapped) -> Result<(), String> {
    let old = u.old.as_ref().ok_or("no earlier version to go back to")?;
    let r = put_back(&paths::exe(), old);
    let v = u.version.clone();
    let _ = Status::change(|s| {
        s.failed = v;
        s.quiet.clear();
        s.updated_from.clear();
    });
    r
}

fn put_back(exe: &Path, old: &Path) -> Result<(), String> {
    // Named like the other leftovers, so `clean_up` removes it.
    let bad = exe.with_file_name(format!("logonloom.old-failed-{}.exe", Local::now().format("%Y%m%d%H%M%S")));
    // From a copy: Windows does not let a file that is running (as `old` is here) replace another one.
    let copy = exe.with_file_name(format!("logonloom.old-back-{}.exe", std::process::id()));
    let r = std::fs::copy(old, &copy).map_err(|e| e.to_string()).and_then(|_| if exe.exists() { replace(exe, &copy, &bad) } else { std::fs::rename(&copy, exe).map_err(|e| e.to_string()) });
    if r.is_err() && exe.exists() {
        let _ = std::fs::remove_file(&copy);
    }
    r
}

/// The version an automatic update just brought, the first time it is asked for.
pub fn take_quiet() -> Option<String> {
    let v = Status::load().quiet;
    if v.is_empty() {
        return None;
    }
    let _ = Status::change(|s| {
        s.quiet.clear();
        s.updated_from.clear();
    });
    (v == crate::VERSION).then_some(v)
}

/// Versions an update moved aside; one that still runs cannot be deleted and waits for the next time.
pub fn clean_up() {
    let Some(dir) = paths::exe().parent().map(Path::to_path_buf) else { return };
    for f in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let n = f.file_name().to_string_lossy().to_lowercase();
        if n.starts_with("logonloom.old-") && n.ends_with(".exe") {
            let _ = std::fs::remove_file(f.path());
        }
    }
}

/// In the tray: look once a day. A new version is mentioned once, or, if the user wants that, installed as soon as
/// `idle` says nothing of LogonLoom is in use; `restart` then hands over to it.
pub fn watch(tell: impl Fn(&Release), idle: impl Fn() -> bool, restart: impl FnOnce(Swapped)) {
    const AGAIN: Duration = Duration::from_secs(6 * 3600);
    let test = core::test_dir().is_some();
    let pause = |s: u64| std::thread::sleep(Duration::from_secs(if test { 2 } else { s }));
    pause(60);
    let waited = |since: Option<Instant>| since.is_none_or(|t| t.elapsed() > AGAIN);
    let (mut unanswered, mut failed, mut failures, mut of) = (None, None, 0, String::new());
    loop {
        let cfg = core::AppConfig::load();
        core::set_english(cfg.english);
        let mut waiting = false;
        if !cfg.no_update_check {
            let due = Status::load().checked.is_none_or(|c| !(0..24 * 3600).contains(&(Local::now() - c).num_seconds()));
            if due && waited(unanswered) {
                unanswered = check().is_err().then(Instant::now);
            }
            let s = Status::load();
            // Counted per version: the next one may install well.
            let v = s.automatic().map(|r| r.version.clone()).unwrap_or_default();
            if v != of {
                (failed, failures, of) = (None, 0, v);
            }
            // Three failures in a row: let the user know there is something to do by hand.
            let auto = cfg.auto_update && failures < 3 && s.automatic().is_some();
            if auto && waited(failed) {
                waiting = true;
                if idle() {
                    match install_unasked() {
                        Ok(Some(u)) => {
                            // The window may have been opened meanwhile; it can restart both itself.
                            while !idle() {
                                pause(5);
                            }
                            return restart(u);
                        }
                        Ok(None) => {}
                        Err(e) => {
                            core::log(format!("update: automatic: {e}"));
                            failures += 1;
                            failed = Some(Instant::now());
                        }
                    }
                }
            } else if !auto && let Some(r) = s.offered().filter(|r| r.version != s.notified) {
                tell(r);
                let v = r.version.clone();
                let _ = Status::change(|s| s.notified = v);
            }
        }
        pause(if waiting { 60 } else { 5 * 60 });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_and_notes() {
        assert!(newer("0.10.0", "0.9.9") && newer("v1.0.0", "0.9.0"));
        assert!(!newer("0.2.0", "0.2.0") && !newer("0.1.9", "0.2.0") && !newer("0.3.0-beta", "0.2.0") && !newer("", "0.2.0"));
        let n = "## 中文\n- 甲\n\n## English\n- a\n";
        assert_eq!(notes_for(n, false), "- 甲");
        assert_eq!(notes_for(n, true), "- a");
        assert_eq!(notes_for("plain", true), "plain");
    }

    #[test]
    fn release_must_be_complete_and_ours() {
        let j = |url: &str, digest: &str| format!(r#"{{"tag_name":"v9.0.0","body":"x","assets":[{{"name":"logonloom.exe","size":5,"digest":"{digest}","browser_download_url":"{url}"}}]}}"#);
        let good = format!("sha256:{}", "a".repeat(64));
        let ours = format!("{FILES}v9.0.0/logonloom.exe");
        assert_eq!(read_release(&j(&ours, &good), FILES).unwrap().unwrap().version, "9.0.0");
        assert!(read_release(&j("https://example.com/logonloom.exe", &good), FILES).unwrap().is_none());
        assert!(read_release(&j(&ours, ""), FILES).unwrap().is_none());
        assert!(read_release("{}", FILES).is_err());
    }

    #[test]
    fn automatic_leaves_out_skipped_and_failed() {
        let mut s = Status { latest: Some(Release { version: "99.0.0".into(), ..Default::default() }), ..Default::default() };
        assert!(s.automatic().is_some());
        s.failed = "99.0.0".into();
        assert!(s.automatic().is_none() && s.offered().is_some());
        s.failed.clear();
        s.skipped = "99.0.0".into();
        assert!(s.automatic().is_none());
        // Settings written before this existed leave it off.
        assert!(!serde_json::from_str::<core::AppConfig>("{}").unwrap().auto_update);
    }

    #[test]
    fn going_back_restores_the_old_file() {
        let d = std::env::temp_dir().join(format!("LogonLoom-back-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let (exe, old) = (d.join("logonloom.exe"), d.join("logonloom.old-1.exe"));
        std::fs::write(&exe, "new").unwrap();
        assert!(put_back(&exe, &old).is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        std::fs::write(&old, "old").unwrap();
        put_back(&exe, &old).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"old");
        // Also while the old one runs, as it does when it goes back to itself.
        std::fs::copy(core::system_dir().join("ping.exe"), &old).unwrap();
        let mut c = std::process::Command::new(&old).args(["-n", "30", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        let r = put_back(&exe, &old);
        c.kill().unwrap();
        c.wait().unwrap();
        r.unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), std::fs::read(&old).unwrap());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn hash() {
        assert_eq!(sha256(b"abc").unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }
}
