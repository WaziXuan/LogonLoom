//! Managed items: groups, delays from logon, dependencies, readiness conditions, silent launching.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

use crate::changes::Switch;
use crate::core::{self, expand_env, paths, procs, t};
use crate::inventory;
use crate::tasks;
use crate::tf;

// ---------------------------------------------------------------- model

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Group { High, Medium, Low, Delayed }

impl Group {
    pub const ALL: [Group; 4] = [Group::High, Group::Medium, Group::Low, Group::Delayed];
    pub fn label(self) -> &'static str {
        match self {
            Group::High => t("高（最先）", "High"),
            Group::Medium => t("中", "Medium"),
            Group::Low => t("低", "Low"),
            Group::Delayed => t("延后", "Delayed"),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetKind { Exe, Shortcut, Script, Task }

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub kind: TargetKind,
    pub path: String,
    #[serde(default)]
    pub args: String,
    #[serde(default)]
    pub work_dir: String,
    #[serde(default)]
    pub ps_bypass: bool,
    #[serde(default)]
    pub use_pwsh: bool,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConditionType { Process, Tcp, Url }

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Condition {
    pub kind: ConditionType,
    #[serde(default)]
    pub process: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub proxy: String,
    #[serde(default)]
    pub expect: Vec<u16>,
    #[serde(default = "one")]
    pub consecutive: u32,
}
fn one() -> u32 { 1 }

impl std::fmt::Display for Condition {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self.kind {
            ConditionType::Process => write!(f, "process {}", self.process),
            ConditionType::Tcp => write!(f, "tcp {}:{}{}", self.host, self.port, if self.consecutive > 1 { format!(" x{}", self.consecutive) } else { String::new() }),
            ConditionType::Url => {
                write!(f, "url {}", self.url)?;
                if !self.proxy.is_empty() {
                    write!(f, " proxy={}", self.proxy)?;
                }
                if !self.expect.is_empty() {
                    write!(f, " expect={}", self.expect.iter().map(|x| x.to_string()).collect::<Vec<_>>().join(","))?;
                }
                Ok(())
            }
        }
    }
}

impl Condition {
    /// One line of the condition language:
    /// `process <name|path>` · `tcp host:port [xN]` · `url <http(s)://…> [proxy=…] [expect=200,204]`
    pub fn parse(line: &str) -> Result<Condition, String> {
        let line = line.trim();
        let (kw, rest) = line.split_once(char::is_whitespace).ok_or_else(|| tf!("格式不对：{}", "bad condition: {}", line))?;
        let rest = rest.trim();
        let base = Condition { kind: ConditionType::Process, process: String::new(), host: String::new(), port: 0, url: String::new(), proxy: String::new(), expect: vec![], consecutive: 1 };
        match kw.to_lowercase().as_str() {
            "process" => Ok(Condition { kind: ConditionType::Process, process: rest.trim_matches('"').into(), ..base }),
            "tcp" => {
                let mut parts = rest.split_whitespace();
                let hp = parts.next().unwrap_or("");
                let (h, p) = hp.rsplit_once(':').ok_or_else(|| tf!("tcp 要写成 主机:端口：{}", "tcp needs host:port: {}", hp))?;
                let port: u16 = p.parse().map_err(|_| tf!("端口不对：{}", "bad port: {}", p))?;
                let mut consecutive = 2;
                for x in parts {
                    if let Some(n) = x.strip_prefix('x').and_then(|n| n.parse().ok()) {
                        consecutive = n;
                    } else {
                        return Err(tf!("不认识：{}", "unknown: {}", x));
                    }
                }
                Ok(Condition { kind: ConditionType::Tcp, host: h.trim_matches(|c| c == '[' || c == ']').into(), port, consecutive: consecutive.max(1), ..base })
            }
            "url" => {
                let mut parts = rest.split_whitespace();
                let url = parts.next().unwrap_or("").to_string();
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return Err(tf!("网址要以 http:// 或 https:// 开头：{}", "url must start with http(s)://: {}", url));
                }
                let mut c = Condition { kind: ConditionType::Url, url, ..base };
                for x in parts {
                    if let Some(p) = x.strip_prefix("proxy=") {
                        if !(p.starts_with("http://") || p.starts_with("socks5://") || p.starts_with("socks5h://")) {
                            return Err(tf!("代理要写成 http://… 或 socks5://…：{}", "proxy must be http:// or socks5://: {}", p));
                        }
                        c.proxy = p.into();
                    } else if let Some(e) = x.strip_prefix("expect=") {
                        c.expect = e.split(',').map(|n| n.trim().parse::<u16>().map_err(|_| tf!("状态码不对：{}", "bad status: {}", n))).collect::<Result<_, _>>()?;
                    } else {
                        return Err(tf!("不认识：{}", "unknown: {}", x));
                    }
                }
                Ok(c)
            }
            _ => Err(tf!("条件要以 process / tcp / url 开头：{}", "condition must start with process/tcp/url: {}", line)),
        }
    }

    pub fn parse_lines(text: &str) -> (Vec<Condition>, Vec<String>) {
        let mut ok = vec![];
        let mut errs = vec![];
        for l in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            match Condition::parse(l) {
                Ok(c) => ok.push(c),
                Err(e) => errs.push(e),
            }
        }
        (ok, errs)
    }

    pub fn to_lines(list: &[Condition]) -> String {
        list.iter().map(|c| c.to_string()).collect::<Vec<_>>().join("\n")
    }
}

/// Where a taken-over item came from, so it can be handed back exactly.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Origin {
    pub entry_id: String,
    pub source: String,
    pub location: String,
    pub value_name: String,
    pub take_over_op: String,
    pub original: Switch,
    pub disabled: Switch,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ManagedItem {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub group: Group,
    #[serde(default)]
    pub order: i32,
    #[serde(default)]
    pub delay_seconds: u32,
    pub target: Target,
    #[serde(default = "yes")]
    pub skip_if_running: bool,
    /// Process name or full path that means "already running" (defaults to the target exe).
    #[serde(default)]
    pub running_match: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub wait_for: Vec<Condition>,
    #[serde(default)]
    pub ready_when: Vec<Condition>,
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u32,
    #[serde(default)]
    pub auto_reclaim: bool,
    #[serde(default)]
    pub origin: Option<Origin>,
    #[serde(default)]
    pub notes: String,
}
fn yes() -> bool { true }
fn default_timeout() -> u32 { 120 }

impl ManagedItem {
    pub fn new(name: &str, target: Target) -> Self {
        ManagedItem {
            id: core::new_id()[..12].to_string(), name: name.into(), enabled: true, group: Group::Medium, order: 0, delay_seconds: 0, target,
            skip_if_running: true, running_match: String::new(), depends_on: vec![], wait_for: vec![], ready_when: vec![], timeout_seconds: 120,
            auto_reclaim: false, origin: None, notes: String::new(),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct ManagedConfig {
    pub schema_version: u32,
    pub group_delays: BTreeMap<Group, u32>,
    pub max_concurrency: usize,
    pub items: Vec<ManagedItem>,
}

impl Default for ManagedConfig {
    fn default() -> Self {
        ManagedConfig {
            schema_version: 1,
            group_delays: BTreeMap::from([(Group::High, 0), (Group::Medium, 0), (Group::Low, 0), (Group::Delayed, 30)]),
            max_concurrency: 4,
            items: vec![],
        }
    }
}

impl ManagedConfig {
    pub fn load() -> Self {
        core::load_json(&paths::managed())
    }
    pub fn save(&self) -> Result<(), String> {
        core::save_json(&paths::managed(), self).map_err(|e| e.to_string())
    }
    pub fn resolve(&self, key: &str) -> Option<&ManagedItem> {
        self.items.iter().find(|i| i.id == key).or_else(|| self.items.iter().find(|i| i.name.eq_ignore_ascii_case(key)))
    }
    pub fn origin_ids(&self) -> Vec<String> {
        self.items.iter().filter_map(|i| i.origin.as_ref().map(|o| o.entry_id.clone())).collect()
    }

    pub fn validate(&self) -> Vec<String> {
        let mut errs = vec![];
        let mut names = HashSet::new();
        for it in &self.items {
            if !names.insert(it.name.to_lowercase()) {
                errs.push(tf!("名字重复：{}", "duplicate name: {}", it.name));
            }
            for d in &it.depends_on {
                match self.resolve(d) {
                    None => errs.push(tf!("「{}」依赖的「{}」不存在", "'{}' depends on unknown '{}'", it.name, d)),
                    Some(x) if x.id == it.id => errs.push(tf!("「{}」不能依赖自己", "'{}' depends on itself", it.name)),
                    Some(x) if !x.enabled && it.enabled => errs.push(tf!("「{}」依赖的「{}」被停用了", "'{}' depends on disabled '{}'", it.name, x.name)),
                    _ => {}
                }
            }
            if it.timeout_seconds == 0 && (!it.depends_on.is_empty() || !it.wait_for.is_empty() || !it.ready_when.is_empty()) {
                errs.push(tf!("「{}」有等待条件，超时不能为 0", "'{}' waits on something; timeout cannot be 0", it.name));
            }
            if it.target.path.trim().is_empty() {
                errs.push(tf!("「{}」没有填程序路径", "'{}' has no target", it.name));
            }
        }
        if let Some(cycle) = self.find_cycle() {
            errs.push(tf!("依赖成环：{}", "dependency cycle: {}", cycle.join(" → ")));
        }
        errs
    }

    pub fn find_cycle(&self) -> Option<Vec<String>> {
        let mut state: HashMap<&str, u8> = HashMap::new(); // 1 visiting, 2 done
        fn dfs<'a>(c: &'a ManagedConfig, id: &'a str, st: &mut HashMap<&'a str, u8>, stack: &mut Vec<&'a str>) -> Option<Vec<String>> {
            st.insert(id, 1);
            stack.push(id);
            let it = c.items.iter().find(|i| i.id == id)?;
            for d in &it.depends_on {
                let Some(dep) = c.resolve(d) else { continue };
                match st.get(dep.id.as_str()) {
                    Some(1) => {
                        let start = stack.iter().position(|x| *x == dep.id).unwrap_or(0);
                        let mut cyc: Vec<String> = stack[start..].iter().map(|x| c.items.iter().find(|i| i.id == *x).map(|i| i.name.clone()).unwrap_or_default()).collect();
                        cyc.push(dep.name.clone());
                        return Some(cyc);
                    }
                    Some(_) => {}
                    None => {
                        if let Some(r) = dfs(c, &dep.id, st, stack) {
                            return Some(r);
                        }
                    }
                }
            }
            stack.pop();
            st.insert(id, 2);
            None
        }
        for it in &self.items {
            if !state.contains_key(it.id.as_str()) {
                let mut stack = vec![];
                if let Some(c) = dfs(self, &it.id, &mut state, &mut stack) {
                    return Some(c);
                }
            }
        }
        None
    }
}

// ---------------------------------------------------------------- launching

#[derive(Debug, Clone)]
pub struct Launched {
    pub pid: Option<u32>,
    pub how: String,
}

pub trait Launcher: Send + Sync {
    fn launch(&self, item: &ManagedItem) -> Result<Launched, String>;
    fn find_running(&self, item: &ManagedItem) -> Option<(u32, String)>;
}

pub trait Checker: Send + Sync {
    fn check(&self, c: &Condition) -> (bool, String);
}

pub struct SilentLauncher;

/// The program that will actually run, when it can be known.
pub fn resolve_exe(t: &Target) -> Option<String> {
    match t.kind {
        TargetKind::Exe => Some(expand_env(&t.path)),
        TargetKind::Shortcut => inventory::read_shortcut(&expand_env(&t.path)).map(|l| l.target).filter(|x| x.to_lowercase().ends_with(".exe")),
        _ => None,
    }
}

impl Launcher for SilentLauncher {
    fn find_running(&self, item: &ManagedItem) -> Option<(u32, String)> {
        let m = if item.running_match.trim().is_empty() {
            let exe = resolve_exe(&item.target)?;
            // A running powershell.exe says nothing about our script.
            if procs::is_generic_host(&exe) {
                return None;
            }
            exe
        } else {
            item.running_match.clone()
        };
        procs::find_running(&m).map(|p| (p.pid, p.path.unwrap_or(p.name)))
    }

    fn launch(&self, item: &ManagedItem) -> Result<Launched, String> {
        let t = &item.target;
        match t.kind {
            TargetKind::Task => {
                tasks::run(&t.path).map_err(|e| e.to_string())?;
                Ok(Launched { pid: None, how: crate::core::t("计划任务", "scheduled task").into() })
            }
            TargetKind::Shortcut => {
                let lnk = expand_env(&t.path);
                match inventory::read_shortcut(&lnk) {
                    Some(li) if !li.target.is_empty() && Path::new(&li.target).is_file() => {
                        let args = format!("{} {}", li.args, t.args).trim().to_string();
                        let wd = if !t.work_dir.is_empty() { t.work_dir.clone() } else { li.work_dir };
                        start_file(&li.target, &args, &wd, t)
                    }
                    _ => shell_open(&lnk),
                }
            }
            _ => start_file(&expand_env(&t.path), &t.args, &t.work_dir, t),
        }
    }
}

fn start_file(file: &str, args: &str, work_dir: &str, t: &Target) -> Result<Launched, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let ext = Path::new(file).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let sys = core::system_dir();
    let (exe, full): (String, String) = match ext.as_str() {
        "ps1" => (
            if t.use_pwsh { "pwsh.exe".into() } else { sys.join(r"WindowsPowerShell\v1.0\powershell.exe").to_string_lossy().into() },
            format!("-NoProfile -NonInteractive -WindowStyle Hidden {}-File {}{}", if t.ps_bypass { "-ExecutionPolicy Bypass " } else { "" }, core::quote(file), if args.is_empty() { String::new() } else { format!(" {args}") }),
        ),
        "cmd" | "bat" => (
            std::env::var("ComSpec").unwrap_or_else(|_| sys.join("cmd.exe").to_string_lossy().into()),
            format!("/d /c \"{}{}\"", core::quote(file), if args.is_empty() { String::new() } else { format!(" {args}") }),
        ),
        "vbs" | "js" => (sys.join("wscript.exe").to_string_lossy().into(), format!("//B //Nologo {}{}", core::quote(file), if args.is_empty() { String::new() } else { format!(" {args}") })),
        _ => (file.to_string(), args.to_string()),
    };
    let mut wd = if work_dir.trim().is_empty() { String::new() } else { expand_env(work_dir) };
    if wd.is_empty() || !Path::new(&wd).is_dir() {
        wd = Path::new(file).parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
    }
    let spawn = |flags: u32| {
        let mut c = std::process::Command::new(&exe);
        if !full.is_empty() {
            c.raw_arg(&full);
        }
        if Path::new(&wd).is_dir() {
            c.current_dir(&wd);
        }
        c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        c.creation_flags(flags);
        c.spawn()
    };
    // Leave our job object if we are in one, so ending LogonLoom never takes the programs down.
    let r = spawn(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB).or_else(|_| spawn(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP));
    match r {
        Ok(child) => Ok(Launched { pid: Some(child.id()), how: if ext.is_empty() || ext == "exe" { "exe".into() } else { format!(".{ext}") } }),
        Err(e) if e.raw_os_error() == Some(740) => Err(crate::core::t("这个程序要求管理员权限。请改用「计划任务」方式启动（为它建一个最高权限任务）。", "Requires elevation; launch it through an elevated scheduled task.").into()),
        Err(e) => Err(e.to_string()),
    }
}

fn shell_open(path: &str) -> Result<Launched, String> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWMINNOACTIVE;
    use windows::core::PCWSTR;
    let w = core::wide(path);
    let op = core::wide("open");
    let r = unsafe { ShellExecuteW(None, PCWSTR(op.as_ptr()), PCWSTR(w.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWMINNOACTIVE) };
    if r.0 as isize > 32 { Ok(Launched { pid: None, how: "shell".into() }) } else { Err(tf!("打开失败（{}）", "shell open failed ({})", r.0 as isize)) }
}

pub struct NetChecker;

impl Checker for NetChecker {
    fn check(&self, c: &Condition) -> (bool, String) {
        match c.kind {
            ConditionType::Process => match procs::find_running(&c.process) {
                Some(p) => (true, format!("pid {}", p.pid)),
                None => (false, t("未运行", "not running").into()),
            },
            ConditionType::Tcp => {
                let addrs: Vec<_> = match (c.host.as_str(), c.port).to_socket_addrs() {
                    Ok(a) => a.collect(),
                    Err(e) => return (false, e.to_string()),
                };
                for a in addrs {
                    if TcpStream::connect_timeout(&a, Duration::from_secs(1)).is_ok() {
                        return (true, t("可连接", "connected").into());
                    }
                }
                (false, t("连不上", "refused").into())
            }
            ConditionType::Url => http_check(c),
        }
    }
}

fn http_check(c: &Condition) -> (bool, String) {
    use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
    let proxy = if c.proxy.is_empty() {
        None
    } else {
        match ureq::Proxy::new(&c.proxy) {
            Ok(p) => Some(p),
            Err(e) => return (false, e.to_string()),
        }
    };
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .proxy(proxy)
        .timeout_global(Some(Duration::from_secs(8)))
        .timeout_connect(Some(Duration::from_secs(4)))
        .http_status_as_error(false)
        .max_redirects(0)
        .user_agent("LogonLoom/0.1")
        .tls_config(TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier).build())
        .build()
        .into();
    match agent.get(&c.url).call() {
        Ok(resp) => {
            let code = resp.status().as_u16();
            let ok = if c.expect.is_empty() { (200..400).contains(&code) } else { c.expect.contains(&code) };
            (ok, format!("HTTP {code}"))
        }
        Err(e) => (false, e.to_string()),
    }
}

// ---------------------------------------------------------------- coordinator

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemState { Disabled, WaitingDelay, WaitingDependency, WaitingCondition, Launching, AlreadyRunning, Started, WaitingReady, Ready, Blocked, Failed, TimedOut, Cancelled }

impl ItemState {
    pub fn label(self) -> &'static str {
        match self {
            ItemState::Disabled => t("已停用", "disabled"),
            ItemState::WaitingDelay => t("等待延迟", "waiting (delay)"),
            ItemState::WaitingDependency => t("等待依赖", "waiting (dependency)"),
            ItemState::WaitingCondition => t("等待条件", "waiting (condition)"),
            ItemState::Launching => t("正在启动", "launching"),
            ItemState::AlreadyRunning => t("已在运行，跳过", "already running"),
            ItemState::Started => t("已启动", "started"),
            ItemState::WaitingReady => t("等待就绪", "waiting until ready"),
            ItemState::Ready => t("已就绪", "ready"),
            ItemState::Blocked => t("被阻止", "blocked"),
            ItemState::Failed => t("失败", "failed"),
            ItemState::TimedOut => t("超时", "timed out"),
            ItemState::Cancelled => t("已取消", "cancelled"),
        }
    }
    pub fn is_bad(self) -> bool {
        matches!(self, ItemState::Blocked | ItemState::Failed | ItemState::TimedOut)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Event {
    pub run_id: String,
    pub item_id: String,
    pub item_name: String,
    pub at: DateTime<Local>,
    /// Seconds after the base time (logon, or the moment of a manual start).
    pub offset: f64,
    pub state: ItemState,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct RunSummary {
    pub run_id: String,
    pub session_id: u32,
    pub logon_at: Option<DateTime<Local>>,
    pub base_at: Option<DateTime<Local>>,
    pub base_kind: String,
    pub manager_started_at: Option<DateTime<Local>>,
    pub finished_at: Option<DateTime<Local>>,
    pub trigger: String,
    pub events: Vec<Event>,
    pub last: BTreeMap<String, ItemState>,
}

pub struct Coordinator {
    cfg: ManagedConfig,
    launcher: Arc<dyn Launcher>,
    checker: Arc<dyn Checker>,
    base: DateTime<Local>,
    base_instant: Instant,
    pub summary: Arc<Mutex<RunSummary>>,
    ready: Arc<(Mutex<HashMap<String, bool>>, Condvar)>,
    slots: Arc<(Mutex<usize>, Condvar)>,
    pub cancel: Arc<AtomicBool>,
    pub poll_min: Duration,
    pub poll_max: Duration,
    pub on_event: Option<Arc<dyn Fn(&Event) + Send + Sync>>,
}

impl Coordinator {
    pub fn new(cfg: ManagedConfig, launcher: Arc<dyn Launcher>, checker: Arc<dyn Checker>, base: DateTime<Local>, base_kind: &str, trigger: &str) -> Self {
        let now = Local::now();
        // Instant that corresponds to `base` (may be in the past).
        let behind = (now - base).to_std().unwrap_or_default();
        let base_instant = Instant::now().checked_sub(behind).unwrap_or_else(Instant::now);
        let summary = RunSummary {
            run_id: format!("{}-{:04x}", now.format("%Y%m%d-%H%M%S"), std::process::id() & 0xffff),
            session_id: core::session::current_id(),
            logon_at: core::session::logon_time(),
            base_at: Some(base),
            base_kind: base_kind.into(),
            manager_started_at: core::procs::start_time(std::process::id()),
            trigger: trigger.into(),
            ..Default::default()
        };
        let slots = cfg.max_concurrency.max(1);
        Coordinator {
            cfg, launcher, checker, base, base_instant, summary: Arc::new(Mutex::new(summary)),
            ready: Arc::new((Mutex::new(HashMap::new()), Condvar::new())), slots: Arc::new((Mutex::new(slots), Condvar::new())),
            cancel: Arc::new(AtomicBool::new(false)), poll_min: Duration::from_millis(500), poll_max: Duration::from_secs(2), on_event: None,
        }
    }

    fn emit(&self, it: &ManagedItem, s: ItemState, detail: impl Into<String>, pid: Option<u32>) {
        let now = Local::now();
        let ev = Event {
            run_id: String::new(), item_id: it.id.clone(), item_name: it.name.clone(), at: now,
            offset: ((now - self.base).num_milliseconds() as f64 / 1000.0 * 100.0).round() / 100.0, state: s, detail: detail.into(), pid,
        };
        let ev = {
            let mut sm = self.summary.lock().unwrap();
            let ev = Event { run_id: sm.run_id.clone(), ..ev };
            sm.events.push(ev.clone());
            sm.last.insert(it.id.clone(), s);
            ev
        };
        core::log(format!("[{}] +{:.2}s {} {:?} {}", ev.run_id, ev.offset, ev.item_name, ev.state, ev.detail));
        if let Some(cb) = &self.on_event {
            cb(&ev);
        }
    }

    fn set_ready(&self, id: &str, ok: bool) {
        let (m, cv) = &*self.ready;
        m.lock().unwrap().insert(id.to_string(), ok);
        cv.notify_all();
    }

    /// Sleep until `deadline`, waking early on cancel. Returns false when cancelled.
    fn sleep_until(&self, deadline: Instant) -> bool {
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return true;
            }
            std::thread::sleep((deadline - now).min(Duration::from_millis(200)));
        }
    }

    /// Run all enabled items (or only `only`) and wait for them to settle.
    pub fn run(self: &Arc<Self>, only: Option<&[String]>) -> RunSummary {
        let only: Option<HashSet<String>> = only.map(|o| o.iter().cloned().collect());
        let mut items: Vec<ManagedItem> = self.cfg.items.iter().filter(|i| only.as_ref().map(|o| o.contains(&i.id)).unwrap_or(true)).cloned().collect();
        items.sort_by_key(|i| (i.group, i.order));
        let mut handles = vec![];
        for it in items {
            if !it.enabled {
                self.emit(&it, ItemState::Disabled, "", None);
                self.set_ready(&it.id, false);
                continue;
            }
            let me = Arc::clone(self);
            let only = only.clone();
            handles.push(std::thread::Builder::new().name(format!("item {}", it.name)).spawn(move || {
                tasks::com_init();
                let ok = me.run_item(&it, only.as_ref());
                me.set_ready(&it.id, ok);
            }).expect("spawn"));
        }
        for h in handles {
            let _ = h.join();
        }
        let mut sm = self.summary.lock().unwrap();
        sm.finished_at = Some(Local::now());
        sm.clone()
    }

    fn run_item(&self, it: &ManagedItem, only: Option<&HashSet<String>>) -> bool {
        // 1. Delay counted from the base time, so slow items never push others back.
        let group_delay = *self.cfg.group_delays.get(&it.group).unwrap_or(&0) as u64;
        let due = self.base_instant + Duration::from_secs(group_delay + it.delay_seconds as u64);
        if due > Instant::now() + Duration::from_millis(50) {
            self.emit(it, ItemState::WaitingDelay, format!("{:.0}s", (due - Instant::now()).as_secs_f64()), None);
            if !self.sleep_until(due) {
                self.emit(it, ItemState::Cancelled, "", None);
                return false;
            }
        }
        let timeout = Duration::from_secs(if it.timeout_seconds > 0 { it.timeout_seconds as u64 } else { 120 });
        let deadline = Instant::now() + timeout;

        // 2. Dependencies.
        for key in &it.depends_on {
            let Some(dep) = self.cfg.resolve(key) else {
                self.emit(it, ItemState::Blocked, tf!("依赖不存在：{}", "missing dependency: {}", key), None);
                return false;
            };
            let in_run = only.map(|o| o.contains(&dep.id)).unwrap_or(true) && dep.enabled;
            if !in_run {
                // Not part of this run: satisfied when its readiness holds now (or it is simply running).
                if !dep.ready_when.is_empty() {
                    if !self.wait_conditions(it, &dep.ready_when, deadline, ItemState::WaitingDependency) {
                        return false;
                    }
                } else if self.launcher.find_running(dep).is_none() {
                    self.emit(it, ItemState::Blocked, tf!("依赖没有运行：{}", "dependency not running: {}", dep.name), None);
                    return false;
                }
                continue;
            }
            self.emit(it, ItemState::WaitingDependency, dep.name.clone(), None);
            let (m, cv) = &*self.ready;
            let mut g = m.lock().unwrap();
            loop {
                if let Some(&ok) = g.get(&dep.id) {
                    if !ok {
                        drop(g);
                        self.emit(it, ItemState::Blocked, tf!("依赖失败：{}", "dependency failed: {}", dep.name), None);
                        return false;
                    }
                    break;
                }
                let now = Instant::now();
                if now >= deadline || self.cancel.load(Ordering::Relaxed) {
                    drop(g);
                    self.emit(it, ItemState::TimedOut, tf!("等待依赖超时：{}", "dependency timed out: {}", dep.name), None);
                    return false;
                }
                g = cv.wait_timeout(g, (deadline - now).min(Duration::from_millis(250))).unwrap().0;
            }
        }

        // 3. Conditions before launch.
        if !it.wait_for.is_empty() && !self.wait_conditions(it, &it.wait_for, deadline, ItemState::WaitingCondition) {
            return false;
        }

        // 4. Launch.
        let running = if it.skip_if_running { self.launcher.find_running(it) } else { None };
        if let Some((pid, path)) = running {
            self.emit(it, ItemState::AlreadyRunning, path, Some(pid));
        } else {
            {
                let (m, cv) = &*self.slots;
                let mut free = m.lock().unwrap();
                while *free == 0 {
                    free = cv.wait(free).unwrap();
                }
                *free -= 1;
            }
            self.emit(it, ItemState::Launching, "", None);
            let r = self.launcher.launch(it);
            {
                let (m, cv) = &*self.slots;
                *m.lock().unwrap() += 1;
                cv.notify_one();
            }
            match r {
                Ok(l) => self.emit(it, ItemState::Started, l.how, l.pid),
                Err(e) => {
                    self.emit(it, ItemState::Failed, e, None);
                    return false;
                }
            }
        }

        // 5. Readiness.
        if !it.ready_when.is_empty() {
            let rd = Instant::now() + timeout;
            if !self.wait_conditions(it, &it.ready_when, rd, ItemState::WaitingReady) {
                return false;
            }
            self.emit(it, ItemState::Ready, "", None);
        }
        true
    }

    fn wait_conditions(&self, it: &ManagedItem, conds: &[Condition], deadline: Instant, waiting: ItemState) -> bool {
        for c in conds {
            self.emit(it, waiting, c.to_string(), None);
            let mut streak = 0;
            let mut interval = self.poll_min;
            loop {
                if self.cancel.load(Ordering::Relaxed) {
                    self.emit(it, ItemState::Cancelled, "", None);
                    return false;
                }
                let (ok, detail) = self.checker.check(c);
                streak = if ok { streak + 1 } else { 0 };
                if streak >= c.consecutive.max(1) {
                    break;
                }
                if Instant::now() >= deadline {
                    self.emit(it, ItemState::TimedOut, format!("{c} — {detail}"), None);
                    return false;
                }
                let wait = if ok { self.poll_min } else { interval };
                if !self.sleep_until((Instant::now() + wait).min(deadline)) {
                    self.emit(it, ItemState::Cancelled, "", None);
                    return false;
                }
                if !ok {
                    interval = (interval.mul_f64(1.5)).min(self.poll_max);
                }
            }
        }
        true
    }
}

// ---------------------------------------------------------------- persistence

pub fn persist(s: &RunSummary) {
    paths::ensure();
    let _ = core::save_json(&paths::sessions_dir().join(format!("{}.json", s.run_id)), s);
    for e in &s.events {
        let _ = core::append_jsonl(&paths::launches(), e);
    }
    // Keep 90 days.
    if let Ok(rd) = std::fs::read_dir(paths::sessions_dir()) {
        let cutoff = std::time::SystemTime::now() - Duration::from_secs(90 * 86400);
        for f in rd.filter_map(Result::ok) {
            if f.metadata().and_then(|m| m.modified()).map(|m| m < cutoff).unwrap_or(false) {
                let _ = std::fs::remove_file(f.path());
            }
        }
    }
}

pub fn recent_runs(n: usize) -> Vec<RunSummary> {
    let Ok(rd) = std::fs::read_dir(paths::sessions_dir()) else { return vec![] };
    let mut files: Vec<_> = rd.filter_map(Result::ok).map(|f| f.path()).filter(|p| p.file_name().map(|n| n.to_string_lossy().starts_with('2')).unwrap_or(false) && p.extension().map(|e| e == "json").unwrap_or(false)).collect();
    files.sort();
    files.reverse();
    files.into_iter().take(n).filter_map(|p| std::fs::read_to_string(p).ok().and_then(|s| serde_json::from_str(&s).ok())).collect()
}

/// Marker so a restarted autostart in the same logon session does not launch everything again.
pub fn autostart_marker() -> std::path::PathBuf {
    let logon = core::session::logon_time().map(|t| t.format("%Y%m%d%H%M%S").to_string()).unwrap_or_else(|| "unknown".into());
    paths::sessions_dir().join(format!("auto-s{}-{}.done", core::session::current_id(), logon))
}
