//! "My scripts": scripts of the user's own, started by a scheduled task or by something else that leaves a
//! log. LogonLoom starts nothing here by itself; it looks whether they are still there, still run and
//! still succeed, and says so once when they don't.
//!
//! `judge` and `step` are pure and small on purpose: proofs/scripts.py proves their properties with Z3 and
//! compares the model with what these functions really return (`--selftest table`).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

use crate::core::{self, paths, t, NamedLock};
use crate::tasks::{self, TaskInfo};
use crate::tf;

/// How a script is doing. From "can't tell" over the good ones to the worst: the order counts.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum State {
    Unknown,
    /// Being run right now; how it ends is not known yet.
    Running,
    Never,
    Ok,
    /// Meant to keep running, and it does.
    Up,
    Stale,
    Stopped,
    Failed,
    Off,
    Gone,
}

impl State {
    pub const ALL: [State; 10] = [State::Unknown, State::Running, State::Never, State::Ok, State::Up, State::Stale, State::Stopped, State::Failed, State::Off, State::Gone];
    pub fn is_bad(self) -> bool {
        self >= State::Stale
    }
    pub fn label(self) -> &'static str {
        match self {
            State::Unknown => t("无法确定", "Can't tell"),
            State::Running | State::Up => t("正在运行", "Running"),
            State::Never => t("尚未运行", "Hasn't run yet"),
            State::Ok => t("正常", "OK"),
            State::Stale => t("长时间未成功运行", "No recent success"),
            State::Stopped => t("已停止", "Stopped"),
            State::Failed => t("上次运行失败", "Last run failed"),
            State::Off => t("已禁用", "Disabled"),
            State::Gone => t("已丢失", "Missing"),
        }
    }
}

/// What is known about a script at one moment. Times in seconds.
#[derive(Clone, Copy, Debug)]
pub struct Facts {
    /// Its task, a file or the log is certainly not there any more.
    pub missing: bool,
    /// The task, or without one the files and the log, could be looked at.
    pub known: bool,
    pub enabled: bool,
    pub running: bool,
    pub ran: bool,
    /// The task's last result is a failure.
    pub code_failed: bool,
    /// The log ends with an error.
    pub log_failed: bool,
    /// It is meant to keep running.
    pub resident: bool,
    /// Remind after this long without success; 0 = never.
    pub limit: i64,
    /// Since the last success, or since it was added.
    pub age: i64,
    /// Since sign-in or since the PC woke up.
    pub awake: i64,
}

/// After sign-in or waking up, a script gets as long as it may take anyway to catch up, but no more than this.
pub const CATCH_UP: i64 = 2 * 3600;

pub fn judge(f: &Facts) -> State {
    if f.missing {
        return State::Gone;
    }
    if !f.known {
        return State::Unknown;
    }
    if !f.enabled {
        return State::Off;
    }
    // While it runs, the task's result is from before, or says only that a second copy was refused.
    if f.log_failed && (!f.running || f.resident) || f.code_failed && !f.running {
        return State::Failed;
    }
    if f.resident && !f.running {
        return State::Stopped;
    }
    if f.limit > 0 && f.age > f.limit && f.awake >= f.limit.min(CATCH_UP) {
        return State::Stale;
    }
    match () {
        _ if f.resident => State::Up,
        _ if f.running => State::Running,
        _ if f.ran => State::Ok,
        _ => State::Never,
    }
}

/// What the tray remembers of a script between two looks.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Memory {
    pub last: Option<State>,
    /// How many looks in a row gave `last`, up to `CALM`.
    pub n: u8,
    /// The worst the user was told since it was last well.
    pub told: Option<State>,
}

/// Looks in a row before a problem is believed: files vanish for a moment while they are replaced.
pub const SURE: u8 = 2;
/// Looks in a row before it counts as well again, so something that keeps failing is reported once.
pub const CALM: u8 = 10;

/// One look later. True = tell the user now. `settled`: sign-in or waking up is a while ago.
pub fn step(m: &mut Memory, s: State, settled: bool) -> bool {
    if matches!(s, State::Unknown | State::Running) {
        return false;
    }
    if m.last == Some(s) {
        m.n = m.n.saturating_add(1).min(CALM);
    } else {
        (m.last, m.n) = (Some(s), 1);
    }
    if !s.is_bad() {
        if m.n >= CALM {
            m.told = None;
        }
        return false;
    }
    // Right after sign-in much is not running yet; what is gone or switched off stays that way.
    let news = m.n >= SURE && m.told.is_none_or(|t| s > t) && (settled || s >= State::Off);
    if news {
        m.told = Some(s);
    }
    news
}

const SETTLED: i64 = 5 * 60;
const LOOK_EVERY: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------- the list

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Script {
    pub id: String,
    pub name: String,
    /// The scheduled task that runs it; empty = started by something else.
    pub task: String,
    /// Only without a task: those of a task are read from it each time, so changing the task is fine.
    pub file: String,
    pub log: String,
    /// Words in the log's last line that mean failure, separated by commas.
    pub words: String,
    pub max_age_minutes: u32,
    pub resident: bool,
    pub notify: bool,
    pub added: Option<DateTime<Local>>,
}

impl Default for Script {
    fn default() -> Self {
        Script { id: String::new(), name: String::new(), task: String::new(), file: String::new(), log: String::new(), words: "error, failed, 错误, 失败".into(), max_age_minutes: 0, resident: false, notify: true, added: None }
    }
}

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub struct Config {
    pub schema_version: u32,
    pub scripts: Vec<Script>,
}

impl Config {
    pub fn load() -> Self {
        core::load_json(&paths::scripts())
    }
    /// An unreadable file is an error, not a reason to start an empty list.
    pub fn update(f: impl FnOnce(&mut Config)) -> Result<Config, String> {
        let _lock = NamedLock::acquire("Scripts", Duration::from_secs(5))?;
        let mut c: Config = core::try_load_json(&paths::scripts())?;
        c.schema_version = 1;
        f(&mut c);
        core::save_json(&paths::scripts(), &c).map_err(|e| e.to_string())?;
        Ok(c)
    }
}

/// Written by the tray only.
#[derive(Serialize, Deserialize, Default, Clone, PartialEq)]
#[serde(default)]
pub struct Notes {
    /// When the PC last woke up, as far as the tray noticed.
    pub awake_since: Option<DateTime<Local>>,
    pub scripts: BTreeMap<String, Note>,
}

#[derive(Serialize, Deserialize, Default, Clone, PartialEq)]
#[serde(default)]
pub struct Note {
    pub memory: Memory,
    pub last_ok: Option<DateTime<Local>>,
}

impl Notes {
    pub fn load() -> Self {
        core::load_json(&paths::scripts_state())
    }
}

/// The choices for "no success for longer than", in minutes.
pub const AGES: [u32; 7] = [0, 60, 360, 1440, 3 * 1440, 7 * 1440, 30 * 1440];

pub fn age_text(min: u32) -> String {
    match min {
        0 => t("不检查", "Don't check").into(),
        60 => t("1 小时", "1 hour").into(),
        1440 => t("1 天", "1 day").into(),
        m if m % 1440 == 0 => tf!("{} 天", "{} days", m / 1440),
        m if m % 60 == 0 => tf!("{} 小时", "{} hours", m / 60),
        m => tf!("{} 分钟", "{} minutes", m),
    }
}

/// A script for this task, set up the way it seems to be meant.
pub fn from_task(ti: &TaskInfo) -> Script {
    let resident = is_up(ti);
    let on = |ty: i32| ti.triggers.iter().any(|x| x.0 == ty && x.1);
    let need = match ti.every {
        // Three rounds missed, at least ten minutes late.
        Some(s) => (3 * s).max(s + 600) / 60,
        None if on(tasks::TRIGGER_DAILY) => 3 * 1440,
        None if on(tasks::TRIGGER_WEEKLY) => 8 * 1440,
        None => 0,
    };
    Script {
        name: tasks::short_name(&ti.name).to_string(),
        task: ti.path.clone(),
        resident,
        max_age_minutes: if resident || need == 0 { 0 } else { AGES.into_iter().find(|a| *a >= need).unwrap_or(0) },
        ..Default::default()
    }
}

fn is_up(ti: &TaskInfo) -> bool {
    ti.state == tasks::STATE_RUNNING || ti.state == tasks::STATE_QUEUED
}

const SCRIPT_EXT: [&str; 14] = ["ps1", "py", "pyw", "cmd", "bat", "vbs", "vbe", "wsf", "js", "mjs", "ts", "sh", "ahk", "rb"];

/// Is this a command that runs a script, rather than a program somebody installed?
pub fn looks_like_script(cmd: &str) -> bool {
    let c = cmd.to_lowercase();
    SCRIPT_EXT.iter().any(|e| c.match_indices(&format!(".{e}")).any(|(i, m)| !c[i + m.len()..].starts_with(|x: char| x.is_alphanumeric())))
}

/// The files a task cannot run without: its program, and every script named by its full path.
pub fn files_of(ti: &TaskInfo) -> Vec<String> {
    let full = |p: &str| matches!(p.as_bytes(), [d, b':', b'\\' | b'/', _, ..] if d.is_ascii_alphabetic());
    let mut out: Vec<String> = vec![];
    for a in &ti.exec_actions {
        let exe = core::expand_env(a.path.trim().trim_matches('"'));
        if full(&exe) && Path::new(&exe).extension().is_some() {
            out.push(exe);
        }
        for w in words_of(&core::expand_env(&a.args)) {
            let ext = Path::new(&w).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
            if full(&w) && SCRIPT_EXT.contains(&ext.as_str()) {
                out.push(w);
            }
        }
    }
    out.dedup();
    out
}

/// A command line in its words, quotes removed.
fn words_of(s: &str) -> Vec<String> {
    let (mut out, mut cur, mut quoted) = (vec![], String::new(), false);
    for c in s.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => out.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    out.push(cur);
    out.retain(|w| !w.is_empty());
    out
}

// ---------------------------------------------------------------- looking

/// Is the file there? None = cannot be told (no access, or its drive is not connected).
pub fn there(p: &str) -> Option<bool> {
    let p = core::expand_env(p);
    match std::fs::symlink_metadata(&p) {
        Ok(_) => Some(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let root = Path::new(&p).components().take(2).collect::<std::path::PathBuf>();
            std::fs::metadata(root).ok().map(|_| false)
        }
        Err(_) => None,
    }
}

/// The last line with something in it, and when the file was written.
fn log_end(p: &str) -> Option<(String, DateTime<Local>)> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(core::expand_env(p)).ok()?;
    let m = f.metadata().ok()?;
    let mut bom = [0u8; 2];
    let wide = f.read_exact(&mut bom).is_ok() && bom == [0xFF, 0xFE];
    // An even offset, so UTF-16 stays in step.
    f.seek(SeekFrom::Start(m.len().saturating_sub(16 * 1024) & !1)).ok()?;
    let mut b = vec![];
    f.take(64 * 1024).read_to_end(&mut b).ok()?;
    let s = if wide { String::from_utf16_lossy(&b.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect::<Vec<_>>()) } else { String::from_utf8_lossy(&b).into_owned() };
    let last = s.lines().rev().map(|l| l.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}' || c == '\0')).find(|l| !l.is_empty()).unwrap_or("");
    Some((last.chars().take(300).collect(), m.modified().ok()?.into()))
}

/// Does this line report an error? "0 errors" and "failed: 0" do not.
pub fn says_error(line: &str, words: &str) -> bool {
    let l = line.to_lowercase();
    words.split([',', '，', '、', ';', '；']).map(|w| w.trim().to_lowercase()).filter(|w| !w.is_empty()).any(|w| {
        l.match_indices(&w).any(|(i, _)| {
            let before = l[..i].trim_end();
            let none = ["0", "no", "without"].iter().any(|z| before.strip_suffix(z).is_some_and(|r| !r.ends_with(|c: char| c.is_alphanumeric() || c == '.')));
            let after = l[i + w.len()..].trim_start_matches(|c: char| c.is_ascii_alphabetic());
            let value = after.trim_start_matches([' ', ':', '=', '：']);
            let zero = value.len() < after.len() && value.starts_with('0') && !value[1..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '.');
            !none && !zero
        })
    })
}

/// How one script is doing, in words for the window.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Report {
    pub state: State,
    /// What exactly is wrong; empty when nothing is.
    #[serde(default)]
    pub detail: String,
    /// When the task runs.
    #[serde(default)]
    pub when: String,
    #[serde(default)]
    pub last_ok: Option<DateTime<Local>>,
    /// One of its files that is there, for "Open file location".
    #[serde(default)]
    pub file: String,
    #[serde(default)]
    pub running: bool,
}

pub fn awake_since(n: &Notes) -> DateTime<Local> {
    let logon = core::session::logon_time().unwrap_or_else(core::session::boot_time);
    n.awake_since.map_or(logon, |a| a.max(logon))
}

/// Look at one script now. Reads only.
pub fn look(s: &Script, notes: &Notes) -> Report {
    let now = Local::now();
    let mut gone: Vec<String> = vec![];
    let (mut task, mut unreadable) = (None, false);
    if !s.task.is_empty() {
        match tasks::look_up(&s.task) {
            Ok(Some(ti)) => task = Some(ti),
            Ok(None) => gone.push(tf!("找不到计划任务：{}", "Scheduled task not found: {}", s.task)),
            Err(_) => unreadable = true,
        }
    }
    let files = match &task {
        Some(ti) => files_of(ti),
        None if s.file.is_empty() => vec![],
        None => vec![s.file.clone()],
    };
    let seen: Vec<Option<bool>> = files.iter().map(|f| there(f)).collect();
    gone.extend(files.iter().zip(&seen).filter(|x| *x.1 == Some(false)).map(|x| tf!("找不到文件：{}", "File not found: {}", x.0)));
    let log = if s.log.is_empty() { None } else { log_end(&s.log) };
    if !s.log.is_empty() && log.is_none() && there(&s.log) == Some(false) {
        gone.push(tf!("找不到日志：{}", "Log not found: {}", s.log));
    }
    let log_failed = log.as_ref().is_some_and(|l| says_error(&l.0, &s.words));
    let running = task.as_ref().is_some_and(is_up);
    let code_failed = task.as_ref().is_some_and(|ti| ti.last_run.is_some() && tasks::is_failure(ti.last_result));
    let by_log = log.as_ref().filter(|_| !log_failed).map(|l| l.1);
    let by_task = task.as_ref().filter(|_| !s.resident && (running || !code_failed)).and_then(|ti| ti.last_run);
    let last_ok = [by_log, by_task, notes.scripts.get(&s.id).and_then(|n| n.last_ok)].into_iter().flatten().max();
    let secs = |since: DateTime<Local>| (now - since).num_seconds().max(0);
    let f = Facts {
        missing: !gone.is_empty(),
        known: if s.task.is_empty() { log.is_some() || seen.contains(&Some(true)) } else { !unreadable },
        enabled: task.as_ref().is_none_or(|ti| ti.enabled),
        running,
        ran: last_ok.is_some() || log_failed || task.as_ref().is_some_and(|ti| ti.last_run.is_some()),
        code_failed,
        log_failed,
        resident: s.resident && !s.task.is_empty(),
        limit: s.max_age_minutes as i64 * 60,
        age: secs([last_ok, s.added].into_iter().flatten().max().unwrap_or(now)),
        awake: secs(awake_since(notes)),
    };
    let state = judge(&f);
    let detail = match state {
        State::Gone => gone.join("\n"),
        State::Off => t("计划任务已禁用，不会运行。", "The scheduled task is disabled and doesn't run.").into(),
        State::Failed if log_failed => tf!("日志：{}", "Log: {}", log.as_ref().map_or("", |l| &l.0)),
        State::Failed => tf!("结果：{}", "Result: {}", tasks::result_text(task.as_ref().map_or(0, |ti| ti.last_result))),
        State::Stopped => t("此脚本应保持运行，但现在没有运行。", "This script is meant to keep running, but it isn't running.").into(),
        State::Stale => tf!("已超过 {}未成功运行。", "No success for more than {}.", age_text(s.max_age_minutes)),
        State::Unknown => t("现在无法读取计划任务或文件。", "The scheduled task or the files can't be read right now.").into(),
        _ => String::new(),
    };
    let file = files.iter().rev().zip(seen.iter().rev()).find(|x| *x.1 == Some(true)).map(|x| x.0.clone()).unwrap_or_default();
    Report { state, detail, when: task.as_ref().map(tasks::when_text).unwrap_or_default(), last_ok, file, running }
}

/// The tray's part: look every minute, tell the user once about each problem.
pub fn watch(tell: impl Fn(&str, &str)) {
    tasks::com_init();
    let mut notes = Notes::load();
    let mut looked = Local::now();
    loop {
        std::thread::sleep(LOOK_EVERY);
        let now = Local::now();
        let before = notes.clone();
        // A minute that took much longer was spent asleep.
        if (now - looked).num_seconds() > 3 * LOOK_EVERY.as_secs() as i64 {
            notes.awake_since = Some(now);
        }
        looked = now;
        // A list that cannot be read now is not an empty one.
        let Ok(cfg) = core::try_load_json::<Config>(&paths::scripts()) else { continue };
        let settled = (now - awake_since(&notes)).num_seconds() >= SETTLED;
        let mut news = round(&cfg, &mut notes, settled);
        if notes != before && let Err(e) = core::save_json(&paths::scripts_state(), &notes) {
            core::log(format!("cannot save the state of the scripts: {e}"));
        }
        if !news.is_empty() {
            let more = news.len().saturating_sub(5);
            news.truncate(5);
            if more > 0 {
                news.push(tf!("还有 {} 个", "{} more", more));
            }
            tell(t("脚本需要注意", "Scripts need attention"), &news.join("\n"));
        }
    }
}

/// One look at every script: what is new to the user, a line each.
pub fn round(cfg: &Config, notes: &mut Notes, settled: bool) -> Vec<String> {
    notes.scripts.retain(|id, _| cfg.scripts.iter().any(|s| s.id == *id));
    let mut news = vec![];
    for s in &cfg.scripts {
        let r = look(s, notes);
        let n = notes.scripts.entry(s.id.clone()).or_default();
        n.last_ok = r.last_ok;
        if step(&mut n.memory, r.state, settled) {
            core::log(format!("script {}: {:?}", s.name, r.state));
            // Switched off in LogonLoom: no news to the user.
            if s.notify && !(r.state == State::Off && switched_off_here(&s.task)) {
                let what = if r.state == State::Gone { r.detail.replace('\n', " ") } else { r.state.label().to_string() };
                news.push(tf!("{}：{}", "{}: {}", s.name, what));
            }
        }
    }
    news
}

fn switched_off_here(task: &str) -> bool {
    let id = format!("task:{}", task.to_lowercase());
    crate::changes::history().iter().filter(|r| r.entry_id == id).max_by_key(|r| r.at).is_some_and(|r| !r.after.is_enabled())
}

// ---------------------------------------------------------------- for the proofs

/// What `judge`, `step` and `is_failure` really return, one case per line, for proofs/scripts.py.
pub fn print_table() {
    use std::fmt::Write;
    let times = [0, 1, 59, 60, 61, 3600, 3601, CATCH_UP - 1, CATCH_UP, CATCH_UP + 1, 86_400, 86_401];
    let limits = [0, 60, 3600, CATCH_UP, 86_400];
    let mut out = String::new();
    for bits in 0u32..256 {
        let b = |i: u32| bits >> i & 1 == 1;
        for limit in limits {
            for age in times {
                for awake in times {
                    let s = judge(&Facts { missing: b(0), known: b(1), enabled: b(2), running: b(3), ran: b(4), code_failed: b(5), log_failed: b(6), resident: b(7), limit, age, awake });
                    let _ = writeln!(out, "J {bits} {limit} {age} {awake} {}", s as u8);
                }
            }
        }
    }
    let opt = |s: Option<State>| s.map_or(-1, |s| s as i32);
    let some = || std::iter::once(None).chain(State::ALL.map(Some));
    for last in some() {
        for told in some() {
            for n in 0..=CALM {
                for s in State::ALL {
                    for settled in [false, true] {
                        let mut m = Memory { last, n, told };
                        let tell = step(&mut m, s, settled);
                        let _ = writeln!(out, "S {} {n} {} {} {} {} {} {} {}", opt(last), opt(told), s as u8, settled as u8, opt(m.last), m.n, opt(m.told), tell as u8);
                    }
                }
            }
        }
    }
    for c in (0x41200u32..0x41400).chain([0, 1, 2, 0xFFFF_FFFF, 0x8004_131F, 0x8007_10E0, 0x8007_0002, 0x8007_0005, 0xC000_013A, 0x4001_0004]) {
        let _ = writeln!(out, "C {c} {}", tasks::is_failure(c as i32) as u8);
    }
    print!("{out}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_in_a_log_line() {
        let w = Script::default().words;
        for bad in ["12:00 push ERROR: no network", "ValueError: x", "3 failed", "同步失败", "10 errors", "errors: 2", "failed=0.5"] {
            assert!(says_error(bad, &w), "{bad}");
        }
        for fine in ["push ok", "0 errors, 4 files", "done, failed: 0", "errors=0", "no errors", ""] {
            assert!(!says_error(fine, &w), "{fine}");
        }
        assert!(!says_error("error", ""));
    }

    #[test]
    fn files_a_task_needs() {
        let ti = |path: &str, args: &str| TaskInfo { exec_actions: vec![tasks::ExecAction { path: path.into(), args: args.into(), work_dir: String::new() }], ..Default::default() };
        assert_eq!(files_of(&ti(r"C:\Py\pythonw.exe", r#""C:\My Tools\sync.py" --log C:\x.log --out "C:\new.json""#)), [r"C:\Py\pythonw.exe", r"C:\My Tools\sync.py"]);
        assert_eq!(files_of(&ti("powershell.exe", r"-NoProfile -File D:\a.ps1")), [r"D:\a.ps1"]);
        assert!(files_of(&ti("cmd", "/c echo hi")).is_empty());
        assert!(looks_like_script(r"pwsh -File D:\a.ps1") && looks_like_script(r#"x "C:\a.py" y"#) && !looks_like_script(r"C:\app.pyramid\app.exe"));
    }

    #[test]
    fn missing_is_not_unreadable() {
        let d = std::env::temp_dir().join(format!("ll-scripts-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("a.log");
        let ps = p.to_string_lossy().to_string();
        assert_eq!(there(&ps), Some(false));
        std::fs::write(&p, "first\nall good\n\n").unwrap();
        assert_eq!(there(&ps), Some(true));
        assert_eq!(log_end(&ps).unwrap().0, "all good");
        // As Windows PowerShell writes it.
        std::fs::write(&p, "\u{feff}好\r\n同步失败\r\n".encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>()).unwrap();
        assert_eq!(log_end(&ps).unwrap().0, "同步失败");
        // A drive that is not there says nothing about the file.
        let free = (b'A'..=b'Z').rev().map(|c| format!("{}:\\", c as char)).find(|r| std::fs::metadata(r).is_err()).unwrap();
        assert_eq!(there(&format!("{free}x.py")), None);
        // A script only known by its log, from failed to fine to gone.
        let mut s = Script { id: "x".into(), name: "x".into(), log: ps, added: Some(Local::now()), ..Default::default() };
        let n = Notes::default();
        assert_eq!(look(&s, &n).state, State::Failed);
        std::fs::write(&p, "fine\n").unwrap();
        assert_eq!(look(&s, &n).state, State::Ok);
        s.file = d.join("gone.py").to_string_lossy().into();
        assert_eq!(look(&s, &n).state, State::Gone);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn told_once_and_again_after_it_was_well() {
        let d = std::env::temp_dir().join(format!("ll-rounds-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let log = d.join("a.log");
        let s = Script { id: "x".into(), name: "Sync".into(), log: log.to_string_lossy().into(), added: Some(Local::now()), ..Default::default() };
        let (cfg, mut n) = (Config { scripts: vec![s], ..Default::default() }, Notes::default());
        let mut rounds = |k: usize| -> usize { (0..k).map(|_| round(&cfg, &mut n, true).len()).sum() };
        std::fs::write(&log, "ok\n").unwrap();
        assert_eq!(rounds(3), 0);
        // Gone for one look only: being replaced.
        std::fs::remove_file(&log).unwrap();
        assert_eq!(rounds(1), 0);
        std::fs::write(&log, "ok\n").unwrap();
        assert_eq!(rounds(1), 0);
        std::fs::write(&log, "push failed\n").unwrap();
        assert_eq!(rounds(20), 1);
        // Worse: told again, once.
        std::fs::remove_file(&log).unwrap();
        assert_eq!(rounds(20), 1);
        std::fs::write(&log, "ok\n").unwrap();
        assert_eq!(rounds(CALM as usize), 0);
        std::fs::write(&log, "push failed\n").unwrap();
        assert_eq!(rounds(5), 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_task_that_is_not_there() {
        let s = Script { task: r"\LogonLoomSelfTest-none".into(), ..Default::default() };
        assert_eq!(look(&s, &Notes::default()).state, State::Gone);
    }

    #[test]
    fn suggestions() {
        let ti = |every, ty, state| TaskInfo { name: "x".into(), every, state, triggers: vec![(ty, true, String::new(), String::new())], ..Default::default() };
        assert_eq!(from_task(&ti(Some(300), 9, 3)).max_age_minutes, 60);
        assert_eq!(from_task(&ti(Some(6 * 3600), 9, 3)).max_age_minutes, 1440);
        assert_eq!(from_task(&ti(None, tasks::TRIGGER_DAILY, 3)).max_age_minutes, 3 * 1440);
        assert_eq!(from_task(&ti(None, 9, 3)).max_age_minutes, 0);
        assert!(from_task(&ti(Some(300), 9, tasks::STATE_RUNNING)).resident);
    }
}
