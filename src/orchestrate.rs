//! Managed items: groups, delays from logon, dependencies, readiness conditions, silent launching.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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
            Group::High => t("高", "High"),
            Group::Medium => t("中", "Medium"),
            Group::Low => t("低", "Low"),
            Group::Delayed => t("延迟", "Delayed"),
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
            ConditionType::Tcp => write!(f, "tcp {}:{}{}", self.host, self.port, if self.consecutive != 2 { format!(" x{}", self.consecutive) } else { String::new() }),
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
        let (kw, rest) = line.split_once(char::is_whitespace).ok_or_else(|| tf!("格式无效：{}", "Invalid format: {}", line))?;
        let rest = rest.trim();
        let base = Condition { kind: ConditionType::Process, process: String::new(), host: String::new(), port: 0, url: String::new(), proxy: String::new(), expect: vec![], consecutive: 1 };
        match kw.to_lowercase().as_str() {
            "process" => Ok(Condition { kind: ConditionType::Process, process: rest.trim_matches('"').into(), ..base }),
            "tcp" => {
                let mut parts = rest.split_whitespace();
                let hp = parts.next().unwrap_or("");
                let (h, p) = hp.rsplit_once(':').ok_or_else(|| tf!("端口条件的格式应为“tcp 主机:端口”：{}", "Use the format tcp host:port: {}", hp))?;
                let port: u16 = p.parse().map_err(|_| tf!("端口无效：{}", "Invalid port: {}", p))?;
                let mut consecutive = 2;
                for x in parts {
                    if let Some(n) = x.strip_prefix('x').and_then(|n| n.parse().ok()) {
                        consecutive = n;
                    } else {
                        return Err(tf!("无法识别：{}", "Not recognized: {}", x));
                    }
                }
                Ok(Condition { kind: ConditionType::Tcp, host: h.trim_matches(|c| c == '[' || c == ']').into(), port, consecutive: consecutive.max(1), ..base })
            }
            "url" => {
                let mut parts = rest.split_whitespace();
                let url = parts.next().unwrap_or("").to_string();
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return Err(tf!("网址应以 http:// 或 https:// 开头：{}", "Start the URL with http:// or https://: {}", url));
                }
                let mut c = Condition { kind: ConditionType::Url, url, ..base };
                for x in parts {
                    if let Some(p) = x.strip_prefix("proxy=") {
                        if !(p.starts_with("http://") || p.starts_with("socks5://") || p.starts_with("socks5h://")) {
                            return Err(tf!("代理地址应以 http:// 或 socks5:// 开头：{}", "Start the proxy address with http:// or socks5://: {}", p));
                        }
                        c.proxy = p.into();
                    } else if let Some(e) = x.strip_prefix("expect=") {
                        c.expect = e.split(',').map(|n| n.trim().parse::<u16>().map_err(|_| tf!("状态代码无效：{}", "Invalid status code: {}", n))).collect::<Result<_, _>>()?;
                    } else {
                        return Err(tf!("无法识别：{}", "Not recognized: {}", x));
                    }
                }
                Ok(c)
            }
            _ => Err(tf!("条件应以 process、tcp 或 url 开头：{}", "Start the condition with process, tcp or url: {}", line)),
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
    /// The command of the Windows entry when it was taken over (empty: taken over before this was kept).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub command: String,
    /// What a shortcut pointed to, for when the shortcut is gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct: Option<Target>,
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
    /// A take-over or release is half done; never launched. `takeover::recover` finishes or rolls it back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
    /// Which way a pending item was going: true = being handed back to Windows.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub releasing: bool,
    /// Optional native Windows process resource limits (v0.7.0, omitted when default for v0.6.1 compatibility).
    #[serde(default, skip_serializing_if = "crate::limits::ResourceLimits::is_default")]
    pub limits: crate::limits::ResourceLimits,
}
fn yes() -> bool { true }
fn default_timeout() -> u32 { 120 }

impl ManagedItem {
    /// The Windows startup entry it stands for. A scheduled task has no `origin`: it is never changed.
    pub fn entry_id(&self) -> Option<String> {
        match &self.origin {
            Some(o) => Some(o.entry_id.clone()),
            None if self.target.kind == TargetKind::Task => Some(format!("task:\\{}", self.target.path.trim().trim_matches('"').trim_start_matches('\\').to_lowercase())),
            None => None,
        }
    }
    pub fn new(name: &str, target: Target) -> Self {
        ManagedItem {
            id: core::new_id()[..12].to_string(), name: name.into(), enabled: true, group: Group::Medium, order: 0, delay_seconds: 0, target,
            skip_if_running: true, running_match: String::new(), depends_on: vec![], wait_for: vec![], ready_when: vec![], timeout_seconds: 120,
            auto_reclaim: false, origin: None, notes: String::new(), pending: false, releasing: false,
            limits: crate::limits::ResourceLimits::default(),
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
    /// Errors when the file exists but cannot be read (instead of pretending it is empty).
    pub fn try_load() -> Result<Self, String> {
        core::try_load_json(&paths::managed())
    }
    /// Low-level save; callers outside `update` must hold the config lock.
    pub fn save(&self) -> Result<(), String> {
        core::save_json(&paths::managed(), self).map_err(|e| e.to_string())
    }
    /// The only safe way to change the config: lock across processes, re-read the latest file,
    /// apply `f`, save. Returns the saved config and `f`'s result.
    pub fn update<R>(f: impl FnOnce(&mut ManagedConfig) -> Result<R, String>) -> Result<(ManagedConfig, R), String> {
        let _lock = core::NamedLock::acquire("Config", Duration::from_secs(10))?;
        let mut cfg = Self::try_load()?;
        let r = f(&mut cfg)?;
        cfg.save()?;
        Ok((cfg, r))
    }
    pub fn resolve(&self, key: &str) -> Option<&ManagedItem> {
        self.items.iter().find(|i| i.id == key).or_else(|| self.items.iter().find(|i| i.name.eq_ignore_ascii_case(key)))
    }
    /// Place for a new item at the end of its group.
    pub fn next_order(&self, g: Group) -> i32 {
        self.items.iter().filter(|i| i.group == g).map(|i| i.order + 1).max().unwrap_or(0)
    }
    /// `name`, with a number when it is taken: two apps may call their startup entry the same.
    pub fn free_name(&self, name: &str) -> String {
        let taken = |n: &str| self.items.iter().any(|i| i.name.eq_ignore_ascii_case(n));
        if !taken(name) { name.into() } else { (2..).map(|n| format!("{name} ({n})")).find(|n| !taken(n)).unwrap() }
    }
    pub fn origin_ids(&self) -> Vec<String> {
        self.items.iter().filter_map(ManagedItem::entry_id).collect()
    }

    pub fn validate(&self) -> Vec<String> {
        let mut errs = vec![];
        let mut names = HashSet::new();
        for it in &self.items {
            if !names.insert(it.name.to_lowercase()) {
                errs.push(tf!("名称已存在：{}", "This name is already in use: {}", it.name));
            }
            for d in &it.depends_on {
                match self.resolve(d) {
                    None => errs.push(tf!("“{}”依赖的应用“{}”不存在。", "“{}” depends on “{}”, which doesn't exist.", it.name, d)),
                    Some(x) if x.id == it.id => errs.push(tf!("“{}”不能依赖其自身。", "“{}” can't depend on itself.", it.name)),
                    Some(x) if !x.enabled && it.enabled => errs.push(tf!("“{}”依赖的应用“{}”已禁用。", "“{}” depends on “{}”, which is disabled.", it.name, x.name)),
                    _ => {}
                }
            }
            if it.timeout_seconds == 0 && (!it.depends_on.is_empty() || !it.wait_for.is_empty() || !it.ready_when.is_empty()) {
                errs.push(tf!("“{}”设置了条件，超时必须大于 0。", "“{}” has conditions, so its time-out must be more than 0.", it.name));
            }
            if it.target.path.trim().is_empty() {
                errs.push(tf!("请输入“{}”的路径。", "Enter a path for “{}”.", it.name));
            }
            errs.extend(it.limits.validate(&it.name));
        }
        if let Some(cycle) = self.find_cycle() {
            errs.push(tf!("应用之间存在循环依赖：{}", "Apps depend on each other in a loop: {}", cycle.join(" → ")));
        }
        errs
    }

    /// Every item that `id` waits for, directly or through others, as far as they pass `part`.
    fn needs(&self, id: &str, part: &dyn Fn(&ManagedItem) -> bool) -> HashSet<String> {
        let (mut seen, mut todo) = (HashSet::new(), vec![id.to_string()]);
        while let Some(x) = todo.pop() {
            let Some(it) = self.items.iter().find(|i| i.id == x) else { continue };
            for d in it.depends_on.iter().filter_map(|d| self.resolve(d)).filter(|d| part(d)) {
                if seen.insert(d.id.clone()) {
                    todo.push(d.id.clone());
                }
            }
        }
        seen
    }

    /// Does `id` wait for itself in the end?
    pub fn in_loop(&self, id: &str, part: &dyn Fn(&ManagedItem) -> bool) -> bool {
        self.needs(id, part).contains(id)
    }

    /// Does waiting for what `id` needs never end?
    fn meets_loop(&self, id: &str, part: &dyn Fn(&ManagedItem) -> bool) -> bool {
        let n = self.needs(id, part);
        n.contains(id) || n.iter().any(|x| self.in_loop(x, part))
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
    /// Ok(Some) running · Ok(None) not running (or no way to match, e.g. a script without a match rule) ·
    /// Err could not tell — the coordinator then refuses to launch rather than risk a second copy.
    fn find_running(&self, item: &ManagedItem) -> Result<Option<(u32, String)>, String>;
    /// Will Windows itself also start this program at logon (its original entry is on again)?
    fn windows_starts(&self, _item: &ManagedItem) -> bool {
        false
    }
    /// Has Windows already started it since the user signed in? (It may have finished since.)
    fn windows_started(&self, _item: &ManagedItem) -> bool {
        false
    }
    /// Apply configured resource limits after an item is running (Started / AlreadyRunning / Ready)
    /// and trigger tray burst follow-up sweeps (`+5s`, `+15s`, `+45s`). No-op for FakeLauncher.
    fn apply_limits_after(&self, _item: &ManagedItem, _pid: Option<u32>) {}
}

pub trait Checker: Send + Sync {
    /// `budget`: time left before the item's deadline; a check must not take longer.
    fn check(&self, c: &Condition, budget: Duration) -> (bool, String);
}

pub struct SilentLauncher;

/// The program that will actually run, when it can be known.
pub fn resolve_exe(t: &Target) -> Option<String> {
    match t.kind {
        TargetKind::Exe => Some(expand_env(&t.path)),
        // A Microsoft Store app.
        TargetKind::Shortcut if t.path.starts_with(crate::apps::STORE) => crate::apps::store_exe(&t.path[crate::apps::STORE.len()..]),
        TargetKind::Shortcut => inventory::read_shortcut(&expand_env(&t.path)).map(|l| l.target).filter(|x| x.to_lowercase().ends_with(".exe")),
        _ => None,
    }
}

/// Cross-process lock per target program. The key is the program itself, never the match rule, so two
/// items (or a run and a release) that mean the same program always share it.
pub fn launch_lock(it: &ManagedItem, wait: Duration) -> Result<core::NamedLock, String> {
    let key = match resolve_exe(&it.target) {
        Some(x) if !procs::is_generic_host(&x) => procs::normalize(&x),
        Some(x) => format!("{}|{}", procs::normalize(&x), it.target.args),
        None => procs::normalize(&expand_env(&it.target.path)),
    };
    // FNV-1a: stable across builds, so two LogonLoom versions still share the lock.
    let h = key.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x0100_0000_01b3));
    core::NamedLock::acquire(&format!("Launch.{h:016x}"), wait)
}

impl Launcher for SilentLauncher {
    fn windows_started(&self, item: &ManagedItem) -> bool {
        item.target.kind == TargetKind::Task && tasks::ran_since_logon(&item.target.path)
    }

    fn windows_starts(&self, item: &ManagedItem) -> bool {
        if item.target.kind == TargetKind::Task {
            return tasks::starts_at_logon(&item.target.path);
        }
        let Some(o) = &item.origin else { return false };
        // An unreadable switch counts as on: waiting a little costs less than two copies.
        crate::changes::read_like(&o.original).map(|s| s.is_enabled()).unwrap_or(true) && inventory::entry_exists(&o.entry_id, &o.location, &o.value_name) != Some(false)
    }

    fn find_running(&self, item: &ManagedItem) -> Result<Option<(u32, String)>, String> {
        if item.target.kind == TargetKind::Task && item.running_match.trim().is_empty() {
            if tasks::is_running(&item.target.path)? {
                return Ok(Some((0, item.target.path.clone())));
            }
            // Its task may be done while the app runs on, or the user opened the app by hand.
            let Some(exe) = tasks::find(&item.target.path).filter(|ti| ti.exec_actions.len() == 1).map(|ti| expand_env(ti.exec_actions[0].path.trim().trim_matches('"'))) else { return Ok(None) };
            if !Path::new(&exe).is_absolute() || !exe.to_lowercase().ends_with(".exe") || procs::is_generic_host(&exe) {
                return Ok(None);
            }
            return procs::find_running_checked(&exe).map(|o| o.map(|p| (p.pid, p.path.unwrap_or(p.name))));
        }
        let m = if item.running_match.trim().is_empty() {
            let exe = match resolve_exe(&item.target) {
                Some(x) => x,
                None if item.target.kind == TargetKind::Shortcut => {
                    return Err(t("无法读取快捷方式的目标，因此无法确认应用是否正在运行", "Couldn't read the shortcut's target, so it's unclear whether the app is running").into());
                }
                None => return Ok(None),
            };
            // A running powershell.exe says nothing about our script.
            if procs::is_generic_host(&exe) {
                return Ok(None);
            }
            exe
        } else {
            item.running_match.clone()
        };
        procs::find_running_checked(&m).map(|o| o.map(|p| (p.pid, p.path.unwrap_or(p.name))))
    }

    fn apply_limits_after(&self, item: &ManagedItem, pid: Option<u32>) {
        if item.limits.resolve(crate::limits::topology()).is_none() {
            return;
        }
        let jobs = crate::limits::is_job_owner_active().then_some(crate::limits::global_jobs());
        crate::limits::apply_for_launched_item(item, pid, jobs);
        // Schedule tray burst rescans at +5s, +15s, +45s to catch delayed companion processes.
        crate::limits::notify_tray_launch_burst();
    }

    fn launch(&self, item: &ManagedItem) -> Result<Launched, String> {
        let t = &item.target;
        let policy = item.limits.resolve(crate::limits::topology());
        let inc_children = item.limits.include_children;
        match t.kind {
            TargetKind::Task => {
                tasks::run_safely(&t.path)?;
                Ok(Launched { pid: None, how: crate::core::t("计划任务", "Scheduled task").into() })
            }
            TargetKind::Shortcut if t.path.starts_with(crate::apps::STORE) => shell_open(&t.path),
            TargetKind::Shortcut => {
                let lnk = expand_env(&t.path);
                match inventory::read_shortcut(&lnk) {
                    Some(li) if !li.target.is_empty() && Path::new(&li.target).is_file() => {
                        let args = format!("{} {}", li.args, t.args).trim().to_string();
                        let wd = if !t.work_dir.is_empty() { t.work_dir.clone() } else { li.work_dir };
                        start_file(&li.target, &args, &wd, t, &item.id, policy.as_ref(), inc_children)
                    }
                    _ => shell_open(&lnk),
                }
            }
            _ => start_file(&expand_env(&t.path), &t.args, &t.work_dir, t, &item.id, policy.as_ref(), inc_children),
        }
    }
}

fn start_file(
    file: &str,
    args: &str,
    work_dir: &str,
    t: &Target,
    item_id: &str,
    policy: Option<&crate::limits::EffectivePolicy>,
    include_children: bool,
) -> Result<Launched, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    let file = file.trim().trim_matches('"').trim();
    let work_dir = work_dir.trim().trim_matches('"').trim();
    let ext = Path::new(file).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    let sys = core::system_dir();
    let (exe, full): (String, String) = match ext.as_str() {
        "ps1" => (
            if t.use_pwsh { "pwsh.exe".into() } else { sys.join(r"WindowsPowerShell\v1.0\powershell.exe").to_string_lossy().into() },
            format!("-NoProfile -NonInteractive -WindowStyle Hidden {}-File {}{}", if t.ps_bypass { "-ExecutionPolicy Bypass " } else { "" }, core::quote(file), if args.is_empty() { String::new() } else { format!(" {args}") }),
        ),
        "cmd" | "bat" => (
            std::env::var("ComSpec").unwrap_or_else(|_| sys.join("cmd.exe").to_string_lossy().into()),
            // Always quoted: to cmd, & and ( mean something in a path without spaces too.
            format!("/d /c \"\"{file}\"{}\"", if args.is_empty() { String::new() } else { format!(" {args}") }),
        ),
        "vbs" | "js" => (sys.join("wscript.exe").to_string_lossy().into(), format!("//B //Nologo {}{}", core::quote(file), if args.is_empty() { String::new() } else { format!(" {args}") })),
        _ => (file.to_string(), args.to_string()),
    };
    let mut wd = if work_dir.trim().is_empty() { String::new() } else { expand_env(work_dir) };
    if wd.is_empty() || !Path::new(&wd).is_dir() {
        wd = Path::new(file).parent().map(|p| p.to_string_lossy().to_string()).unwrap_or_default();
    }
    if let Some(pol) = policy {
        return spawn_with_limits(&exe, &full, &wd, item_id, pol, include_children, &ext);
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
    // Without breakaway the child would join our job; only fall back when that job cannot kill it.
    let r = spawn(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB).or_else(|e| match job_kills_children() {
        Some(true) => Err(std::io::Error::other(tf!(
            "LogonLoom 所在的作业对象会在退出时结束子进程，且不允许脱离；为保护程序不启动（{}）",
            "LogonLoom runs in a kill-on-close job that forbids breakaway; not starting ({})",
            e
        ))),
        _ => spawn(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP),
    });
    match r {
        Ok(child) => Ok(Launched { pid: Some(child.id()), how: if ext.is_empty() || ext == "exe" { "exe".into() } else { format!(".{ext}") } }),
        Err(e) if e.raw_os_error() == Some(740) => Err(crate::core::t("此应用需要管理员权限。请创建以最高权限运行的计划任务，然后将类型改为“计划任务”。", "This app needs administrator rights. Create a scheduled task that runs with highest privileges, then change the type to Scheduled task.").into()),
        Err(e) => Err(e.to_string()),
    }
}

/// Whether `spawn_with_limits` should attach a non-killing tracking Job Object to the launched process.
fn should_attach_tracking_job(include_children: bool, job_owner_active: bool) -> bool {
    include_children && job_owner_active
}

/// Spawn a managed executable suspended via `CreateProcessW`, attach a non-killing tracking Job Object
/// (when running under a long-lived job owner such as the tray) + apply 4-layer limits before instruction 0,
/// and `ResumeThread`. RAII guarantees no leaked handles and no orphaned suspended process on any error path.
fn spawn_with_limits(
    exe: &str,
    full_args: &str,
    work_dir: &str,
    item_id: &str,
    policy: &crate::limits::EffectivePolicy,
    include_children: bool,
    ext: &str,
) -> Result<Launched, String> {
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, ERROR_ELEVATION_REQUIRED, HANDLE};
    use windows::Win32::System::Threading::{
        CreateProcessW, ResumeThread, TerminateProcess, CREATE_BREAKAWAY_FROM_JOB,
        CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, CREATE_SUSPENDED, PROCESS_CREATION_FLAGS,
        PROCESS_INFORMATION, STARTUPINFOW,
    };

    struct SuspendedGuard {
        h_proc: HANDLE,
        h_thread: HANDLE,
        resumed: bool,
    }
    impl Drop for SuspendedGuard {
        fn drop(&mut self) {
            unsafe {
                if !self.resumed && !self.h_proc.is_invalid() && !self.h_proc.0.is_null() {
                    let _ = TerminateProcess(self.h_proc, 1);
                }
                if !self.h_thread.is_invalid() && !self.h_thread.0.is_null() {
                    let _ = CloseHandle(self.h_thread);
                }
                if !self.h_proc.is_invalid() && !self.h_proc.0.is_null() {
                    let _ = CloseHandle(self.h_proc);
                }
            }
        }
    }

    let exe = exe.trim().trim_matches('"').trim();
    let cmd_str = if full_args.is_empty() {
        core::quote(exe)
    } else {
        format!("{} {full_args}", core::quote(exe))
    };
    // Passing non-null lpApplicationName skips PATH search and `.exe` suffix resolution;
    // pass it only when `exe` is an explicit existing file path, otherwise pass null with quoted lpCommandLine.
    let use_app_name = exe.contains(['\\', '/']) && Path::new(exe).is_file();
    let app_w = use_app_name.then(|| core::wide(exe));
    let wd_w = Path::new(work_dir).is_dir().then(|| core::wide(work_dir));

    let try_create = |flags: PROCESS_CREATION_FLAGS| -> windows::core::Result<PROCESS_INFORMATION> {
        // Fresh mutable buffer on each attempt because CreateProcessW may modify lpCommandLine in place.
        let mut cmd_w = core::wide(&cmd_str);
        let si = STARTUPINFOW {
            cb: std::mem::size_of::<STARTUPINFOW>() as u32,
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        unsafe {
            CreateProcessW(
                app_w.as_ref().map_or(PCWSTR::null(), |w| PCWSTR(w.as_ptr())),
                Some(PWSTR(cmd_w.as_mut_ptr())),
                None,
                None,
                false,
                flags,
                None,
                wd_w.as_ref().map_or(PCWSTR::null(), |w| PCWSTR(w.as_ptr())),
                &si,
                &mut pi,
            )?;
        }
        Ok(pi)
    };

    let elev_msg = || -> String {
        crate::core::t(
            "此应用需要管理员权限。请创建以最高权限运行的计划任务，然后将类型改为“计划任务”。",
            "This app needs administrator rights. Create a scheduled task that runs with highest privileges, then change the type to Scheduled task.",
        )
        .into()
    };

    let base_flags = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | CREATE_SUSPENDED;
    let pi = match try_create(base_flags | CREATE_BREAKAWAY_FROM_JOB) {
        Ok(pi) => pi,
        Err(e) if e.code() == ERROR_ELEVATION_REQUIRED.to_hresult() => return Err(elev_msg()),
        Err(e) => match job_kills_children() {
            Some(true) => {
                return Err(tf!(
                    "LogonLoom 所在的作业对象会在退出时结束子进程，且不允许脱离；为保护程序不启动（{}）",
                    "LogonLoom runs in a kill-on-close job that forbids breakaway; not starting ({})",
                    e
                ));
            }
            _ => match try_create(base_flags) {
                Ok(pi) => pi,
                Err(e2) if e2.code() == ERROR_ELEVATION_REQUIRED.to_hresult() => return Err(elev_msg()),
                Err(e2) => return Err(e2.to_string()),
            },
        },
    };

    let mut guard = SuspendedGuard {
        h_proc: pi.hProcess,
        h_thread: pi.hThread,
        resumed: false,
    };

    // Attach non-killing Job Object ONLY when `include_children` is enabled AND this process owns a
    // long-lived JobRegistry (tray / selftest), so `include_children=false` never forces Job limits
    // onto children and short-lived CLI processes never abandon an un-clearable Job handle on exit.
    if should_attach_tracking_job(include_children, crate::limits::is_job_owner_active()) {
        match crate::limits::create_tracking_job(policy) {
            Ok(job) => match crate::limits::assign_handle_to_job(&job, guard.h_proc) {
                Ok(()) => crate::limits::global_jobs().register(item_id, job),
                Err(e) => core::log(format!("limits: AssignProcessToJobObject failed for {item_id} (continuing directly): {e}")),
            },
            Err(e) => core::log(format!("limits: create_tracking_job failed for {item_id} (continuing directly): {e}")),
        }
    }

    // Apply all 4 layers (EcoQoS, IoPriority, plus Priority/Affinity if not already set via Job) before ResumeThread.
    let outcome = crate::limits::apply_to_handle(guard.h_proc, policy);
    if matches!(outcome, crate::limits::ApplyOutcome::Failed(_)) {
        core::log(format!("limits: pre-resume apply on {item_id} pid {} -> {outcome:?}", pi.dwProcessId));
    }

    let prev_suspend = unsafe { ResumeThread(guard.h_thread) };
    if prev_suspend == u32::MAX {
        let err = windows::core::Error::from_thread();
        return Err(format!("ResumeThread failed: {err}"));
    }
    guard.resumed = true;

    Ok(Launched {
        pid: Some(pi.dwProcessId),
        how: if ext.is_empty() || ext == "exe" { "exe".into() } else { format!(".{ext}") },
    })
}

/// Some(true) when this process is in a job that kills its processes on close. None = not in a job / unknown.
fn job_kills_children() -> Option<bool> {
    use windows::Win32::System::JobObjects::{IsProcessInJob, JobObjectExtendedLimitInformation, QueryInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE};
    use windows::Win32::System::Threading::GetCurrentProcess;
    unsafe {
        let mut in_job = windows::core::BOOL(0);
        IsProcessInJob(GetCurrentProcess(), None, &mut in_job).ok()?;
        if !in_job.as_bool() {
            return Some(false);
        }
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        match QueryInformationJobObject(None, JobObjectExtendedLimitInformation, &mut info as *mut _ as *mut _, std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32, None) {
            Ok(()) => Some(info.BasicLimitInformation.LimitFlags.0 & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.0 != 0),
            // In a job we cannot inspect: assume the worst.
            Err(_) => Some(true),
        }
    }
}

fn shell_open(path: &str) -> Result<Launched, String> {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWMINNOACTIVE;
    use windows::core::PCWSTR;
    let w = core::wide(path);
    let op = core::wide("open");
    let r = unsafe { ShellExecuteW(None, PCWSTR(op.as_ptr()), PCWSTR(w.as_ptr()), PCWSTR::null(), PCWSTR::null(), SW_SHOWMINNOACTIVE) };
    if r.0 as isize > 32 { Ok(Launched { pid: None, how: "shell".into() }) } else { Err(tf!("无法打开（{}）", "Couldn't open ({})", r.0 as isize)) }
}

pub struct NetChecker;

impl Checker for NetChecker {
    fn check(&self, c: &Condition, budget: Duration) -> (bool, String) {
        let budget = budget.max(Duration::from_millis(200));
        match c.kind {
            ConditionType::Process => match procs::find_running(&c.process) {
                Some(p) => (true, format!("pid {}", p.pid)),
                None => (false, t("未运行", "Not running").into()),
            },
            ConditionType::Tcp => {
                let until = Instant::now() + budget;
                let addrs: Vec<_> = match (c.host.as_str(), c.port).to_socket_addrs() {
                    Ok(a) => a.collect(),
                    Err(e) => return (false, e.to_string()),
                };
                for a in addrs {
                    // One time limit for all addresses of a name.
                    let left = until.saturating_duration_since(Instant::now()).min(Duration::from_secs(1));
                    if left.is_zero() {
                        break;
                    }
                    if TcpStream::connect_timeout(&a, left).is_ok() {
                        return (true, t("可连接", "Reachable").into());
                    }
                }
                (false, t("无法连接", "Can't connect").into())
            }
            ConditionType::Url => http_check(c, budget),
        }
    }
}

// How long one web check may take. A request sent while a proxy is still coming up can hang although the next
// one would pass: give up early and ask again, with more time after each that ran out, for connections that
// are just slow. After a change here, run proofs/waiting.py.
const FIRST_TRY: Duration = Duration::from_secs(2);
const FULL_TRY: Duration = Duration::from_secs(8);

/// Short only while a full try still fits after it and the pause; the second on top is for overhead.
fn web_budget(left: Duration, patience: Duration, pause: Duration) -> Duration {
    if left >= patience + pause + FULL_TRY + Duration::from_secs(1) { patience } else { left.min(FULL_TRY) }
}

/// Timers may fire a little early, so "ran out" is not taken to the millisecond.
fn more_patience(patience: Duration, took: Duration) -> Duration {
    if took + Duration::from_millis(250) >= patience { (patience * 2).min(FULL_TRY) } else { patience }
}

/// `logonloom --selftest waiting`: what the two rules above say, for proofs/waiting.py.
pub fn print_waiting() {
    let ms = Duration::from_millis;
    for patience in [2000, 4000, 8000] {
        for near in [0, 1, 200, 1999, 2000, 2001, 7999, 8000, 8001, 120_000, 3_600_000].into_iter().chain((patience + 9400)..=(patience + 11_100)) {
            for pause in [500, 750, 1125, 1687, 2000] {
                println!("B {near} {patience} {pause} {}", web_budget(ms(near), ms(patience), ms(pause)).as_millis());
            }
        }
        for took in 0..=8600 {
            println!("M {patience} {took} {}", more_patience(ms(patience), ms(took)).as_millis());
        }
    }
}

fn http_check(c: &Condition, budget: Duration) -> (bool, String) {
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
        .timeout_global(Some(budget.min(FULL_TRY)))
        .timeout_connect(Some(budget.min(Duration::from_secs(4))))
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
            ItemState::Disabled => t("已禁用", "Disabled"),
            ItemState::WaitingDelay => t("延迟中", "Delayed"),
            ItemState::WaitingDependency => t("等待依赖应用", "Waiting for another app"),
            ItemState::WaitingCondition => t("等待启动条件", "Waiting for condition"),
            ItemState::Launching => t("正在启动", "Starting"),
            ItemState::AlreadyRunning => t("已在运行", "Already running"),
            ItemState::Started => t("已启动", "Started"),
            ItemState::WaitingReady => t("等待就绪", "Waiting to be ready"),
            ItemState::Ready => t("就绪", "Ready"),
            ItemState::Blocked => t("已阻止", "Blocked"),
            ItemState::Failed => t("失败", "Failed"),
            ItemState::TimedOut => t("已超时", "Timed out"),
            ItemState::Cancelled => t("已取消", "Canceled"),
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
    base_instant: Instant,
    pub summary: Arc<Mutex<RunSummary>>,
    ready: Arc<(Mutex<HashMap<String, bool>>, Condvar)>,
    /// Slots go to the smallest waiting key.
    slots: Arc<(Mutex<Slots>, Condvar)>,
    pub cancel: Arc<AtomicBool>,
    pub poll_min: Duration,
    pub poll_max: Duration,
    pub on_event: Option<Arc<dyn Fn(&Event) + Send + Sync>>,
    /// Re-read managed.json right before launching (an item released meanwhile is not started). Off in self-tests.
    pub recheck_config: bool,
    /// Pauses before trying again when a launch itself failed (nothing was started).
    pub retry_waits: Vec<Duration>,
    /// At logon, when Windows will also start the program: how long to leave it to Windows first.
    pub windows_grace: Duration,
}

/// (group, order, id)
type Key = (Group, i32, String);

#[derive(Default)]
struct Slots {
    free: usize,
    waiting: BTreeSet<Key>,
    /// Due at once but still being looked up; a later item does not slip past these.
    coming: BTreeSet<Key>,
}

/// How one launch attempt ended: settled (with the result for dependents), the launch call failed, or what the
/// item waits for went away while it stood in line.
enum Attempt {
    Settled(bool),
    LaunchFailed(String),
    NotNow,
}

fn key(i: &ManagedItem) -> Key {
    (i.group, i.order, i.id.clone())
}

impl Coordinator {
    pub fn new(cfg: ManagedConfig, launcher: Arc<dyn Launcher>, checker: Arc<dyn Checker>, base: DateTime<Local>, base_kind: &str, trigger: &str) -> Self {
        let now = Local::now();
        // Instant that corresponds to `base` (may be in the past).
        let behind = (now - base).to_std().unwrap_or_default();
        let base_instant = Instant::now().checked_sub(behind).unwrap_or_else(Instant::now);
        let summary = RunSummary {
            run_id: format!("{}-{}", now.format("%Y%m%d-%H%M%S"), &core::new_id()[..6]),
            session_id: core::session::current_id(),
            logon_at: core::session::logon_time(),
            base_at: Some(base),
            base_kind: base_kind.into(),
            manager_started_at: core::procs::start_time(std::process::id()),
            trigger: trigger.into(),
            ..Default::default()
        };
        let slots = Slots { free: cfg.max_concurrency.max(1), ..Default::default() };
        Coordinator {
            cfg, launcher, checker, base_instant, summary: Arc::new(Mutex::new(summary)),
            ready: Arc::new((Mutex::new(HashMap::new()), Condvar::new())), slots: Arc::new((Mutex::new(slots), Condvar::new())),
            cancel: Arc::new(AtomicBool::new(false)), poll_min: Duration::from_millis(500), poll_max: Duration::from_secs(2), on_event: None, recheck_config: true,
            retry_waits: vec![Duration::from_secs(2), Duration::from_secs(8)],
            windows_grace: Duration::from_secs(if trigger == "autostart" { 60 } else { 0 }),
        }
    }

    fn emit(&self, it: &ManagedItem, s: ItemState, detail: impl Into<String>, pid: Option<u32>) {
        let now = Local::now();
        let ev = Event {
            run_id: String::new(), item_id: it.id.clone(), item_name: it.name.clone(), at: now,
            // Not from the clock: Windows often sets it right after sign-in.
            offset: (self.base_instant.elapsed().as_secs_f64() * 100.0).round() / 100.0, state: s, detail: detail.into(), pid,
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

    /// Wait for a launch slot; among waiting items the one with the smallest (group, order) goes first.
    /// Gives up (TimedOut / Cancelled) at the deadline or on cancel.
    fn take_slot(&self, it: &ManagedItem, deadline: Instant) -> bool {
        let key = key(it);
        let (m, cv) = &*self.slots;
        let mut g = m.lock().unwrap();
        g.waiting.insert(key.clone());
        g.coming.remove(&key);
        cv.notify_all();
        loop {
            let now = Instant::now();
            let cancelled = self.cancel.load(Ordering::Relaxed);
            if now >= deadline || cancelled {
                g.waiting.remove(&key);
                cv.notify_all();
                drop(g);
                if cancelled {
                    self.emit(it, ItemState::Cancelled, "", None);
                } else {
                    self.emit(it, ItemState::TimedOut, t("等待启动超时", "Timed out waiting to start"), None);
                }
                return false;
            }
            if g.free > 0 && g.waiting.first() == Some(&key) && g.coming.first().is_none_or(|c| *c > key) {
                g.free -= 1;
                g.waiting.remove(&key);
                cv.notify_all();
                return true;
            }
            g = cv.wait_timeout(g, (deadline - now).min(Duration::from_millis(250))).unwrap().0;
        }
    }

    fn give_slot(&self) {
        let (m, cv) = &*self.slots;
        m.lock().unwrap().free += 1;
        cv.notify_all();
    }

    /// Nobody has to hold back for this item any more: it has to wait itself, or is done.
    fn step_aside(&self, it: &ManagedItem) {
        let (m, cv) = &*self.slots;
        m.lock().unwrap().coming.remove(&key(it));
        cv.notify_all();
    }

    /// Err = do not launch any more (released, paused, retargeted or half taken over since the run began,
    /// or the config cannot be read to find out).
    fn still_wanted(&self, it: &ManagedItem) -> Result<(), (ItemState, String)> {
        if !self.recheck_config {
            return Ok(());
        }
        let cfg = ManagedConfig::try_load().map_err(|e| (ItemState::Blocked, e))?;
        let cancelled = |s: &str| Err((ItemState::Cancelled, s.to_string()));
        match cfg.items.iter().find(|x| x.id == it.id) {
            None => cancelled(t("已从启动计划中移除", "Removed from the startup plan")),
            Some(x) if !x.enabled => cancelled(t("已禁用", "Disabled")),
            Some(x) if x.pending => cancelled(t("正在处理更改", "A change is in progress")),
            Some(x) if serde_json::to_string(&x.target).ok() != serde_json::to_string(&it.target).ok() => {
                Err((ItemState::Blocked, t("应用设置刚刚更改，请重新启动此应用。", "The app's settings just changed. Start it again.").into()))
            }
            _ => Ok(()),
        }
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
        items.sort_by_key(key);
        for it in items.iter().filter(|i| i.enabled && !i.pending && i.depends_on.is_empty() && i.wait_for.is_empty()) {
            if self.due(it, only.is_some()) <= Instant::now() {
                self.slots.0.lock().unwrap().coming.insert(key(it));
            }
        }
        let mut handles = vec![];
        for it in items {
            if it.pending {
                self.emit(&it, ItemState::Blocked, t("有未完成的更改，未启动", "Not started because a change is incomplete"), None);
                self.set_ready(&it.id, false);
                continue;
            }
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
                me.step_aside(&it);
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

    /// Counted from the base time, so slow items never push others back. An app picked by hand is wanted now.
    fn due(&self, it: &ManagedItem, picked: bool) -> Instant {
        let group_delay = *self.cfg.group_delays.get(&it.group).unwrap_or(&0) as u64;
        self.base_instant + if picked { Duration::ZERO } else { Duration::from_secs(group_delay + it.delay_seconds as u64) }
    }

    fn run_item(&self, it: &ManagedItem, only: Option<&HashSet<String>>) -> bool {
        // 1. Delay.
        let due = self.due(it, only.is_some());
        if due > Instant::now() + Duration::from_millis(50) {
            self.emit(it, ItemState::WaitingDelay, format!("{:.0}s", (due - Instant::now()).as_secs_f64()), None);
            if !self.sleep_until(due) {
                self.emit(it, ItemState::Cancelled, "", None);
                return false;
            }
        }
        let timeout = Duration::from_secs(if it.timeout_seconds > 0 { it.timeout_seconds as u64 } else { 120 });

        // 2. Dependencies. One that takes part in this run always settles, in its own time, so it is waited for
        // without a limit. Only a loop could go on for ever.
        let deadline = Instant::now() + timeout;
        let endless = self.cfg.meets_loop(&it.id, &|i| i.enabled && only.is_none_or(|o| o.contains(&i.id)));
        for key in &it.depends_on {
            let Some(dep) = self.cfg.resolve(key) else {
                self.emit(it, ItemState::Blocked, tf!("找不到依赖应用：{}", "Required app not found: {}", key), None);
                return false;
            };
            let in_run = only.map(|o| o.contains(&dep.id)).unwrap_or(true) && dep.enabled;
            if !in_run {
                // Not part of this run: satisfied when its readiness holds now (or it is simply running).
                if !dep.ready_when.is_empty() {
                    if !self.wait_conditions(it, &dep.ready_when, deadline, ItemState::WaitingDependency) {
                        return false;
                    }
                } else if !matches!(self.launcher.find_running(dep), Ok(Some(_))) {
                    self.emit(it, ItemState::Blocked, tf!("依赖应用未运行：{}", "Required app isn't running: {}", dep.name), None);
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
                        self.emit(it, ItemState::Blocked, tf!("依赖应用启动失败：{}", "Required app failed: {}", dep.name), None);
                        return false;
                    }
                    break;
                }
                if self.cancel.load(Ordering::Relaxed) {
                    drop(g);
                    self.emit(it, ItemState::Cancelled, "", None);
                    return false;
                }
                if endless && Instant::now() >= deadline {
                    drop(g);
                    self.emit(it, ItemState::TimedOut, tf!("等待依赖应用超时：{}", "Timed out waiting for: {}", dep.name), None);
                    return false;
                }
                g = cv.wait_timeout(g, Duration::from_millis(250)).unwrap().0;
            }
        }

        // 3. Conditions before launch. The item's own time starts here.
        let deadline = Instant::now() + timeout;
        if !it.wait_for.is_empty() && !self.wait_conditions(it, &it.wait_for, deadline, ItemState::WaitingCondition) {
            return false;
        }

        let mut checked = Instant::now();

        // 4. Launch. Cheap early check first (no slot needed when it already runs) ...
        // (Always: an old "skip if running = off" setting is ignored, a second copy is never wanted.)
        {
            // "Cannot tell" right after logon is usually momentary: ask again a few times before giving up.
            let mut found = self.launcher.find_running(it);
            if found.is_err() {
                self.step_aside(it);
            }
            for _ in 0..5 {
                let next = Instant::now() + Duration::from_secs(1);
                if found.is_ok() || next >= deadline || !self.sleep_until(next) {
                    break;
                }
                found = self.launcher.find_running(it);
            }
            // The program switched its Windows autostart on again before the last sign-out: Explorer is about
            // to start it, and knows nothing of our locks. Let it, and step in only when it does not.
            // The same for a scheduled task, which always stays on.
            let by_windows = |found: &mut Result<Option<(u32, String)>, String>| {
                if matches!(found, Ok(None)) && !self.windows_grace.is_zero() && self.launcher.windows_started(it) {
                    *found = Ok(Some((0, it.target.path.clone())));
                }
            };
            by_windows(&mut found);
            if matches!(found, Ok(None)) && !self.windows_grace.is_zero() && self.launcher.windows_starts(it) {
                self.step_aside(it);
                let now = Instant::now();
                let until = now + self.windows_grace.min(deadline.saturating_duration_since(now) / 2);
                self.emit(it, ItemState::WaitingCondition, if it.target.kind == TargetKind::Task { t("正在等待 Windows 运行此计划任务", "Waiting for Windows to run the scheduled task") } else { t("其 Windows 启动项已重新启用，正在等待 Windows 启动", "Its Windows startup entry is on again; waiting for Windows to start it") }, None);
                while matches!(found, Ok(None)) && Instant::now() < until {
                    if !self.sleep_until(Instant::now() + Duration::from_millis(500)) {
                        self.emit(it, ItemState::Cancelled, "", None);
                        return false;
                    }
                    found = self.launcher.find_running(it);
                    by_windows(&mut found);
                }
            }
            match found {
                Ok(Some((pid, path))) => {
                    self.step_aside(it);
                    self.emit(it, ItemState::AlreadyRunning, path, (pid != 0).then_some(pid));
                    self.launcher.apply_limits_after(it, (pid != 0).then_some(pid));
                    return self.readiness(it, timeout);
                }
                Ok(None) => {}
                Err(e) => {
                    self.emit(it, ItemState::Blocked, tf!("无法确认应用是否正在运行。为避免重复启动，未启动：{}", "Not started to avoid a second copy, because it's unclear whether the app is running: {}", e), None);
                    return false;
                }
            }
        }
        // Right after logon a launch can fail for a moment (a drive not mounted yet, a file still locked).
        // Each attempt checks again under the lock that the program does not run.
        let mut waits = self.retry_waits.iter();
        loop {
            match self.attempt(it, deadline, timeout, checked) {
                Attempt::Settled(ok) => return ok,
                Attempt::NotNow => {
                    if !self.wait_conditions(it, &it.wait_for, deadline, ItemState::WaitingCondition) {
                        return false;
                    }
                    checked = Instant::now();
                }
                Attempt::LaunchFailed(e) => match waits.next() {
                    Some(w) if Instant::now() + *w < deadline => {
                        self.emit(it, ItemState::Launching, tf!("启动失败，将在 {:.0} 秒后重试：{}", "Couldn't start. Trying again in {:.0} s: {}", w.as_secs_f64(), e), None);
                        if !self.sleep_until(Instant::now() + *w) {
                            self.emit(it, ItemState::Cancelled, "", None);
                            return false;
                        }
                        // What it waits for may have gone away meanwhile.
                        if !it.wait_for.is_empty() && !self.wait_conditions(it, &it.wait_for, deadline, ItemState::WaitingCondition) {
                            return false;
                        }
                        checked = Instant::now();
                    }
                    _ => {
                        self.emit(it, ItemState::Failed, e, None);
                        return false;
                    }
                },
            }
        }
    }

    /// `checked`: when its start conditions held last.
    fn attempt(&self, it: &ManagedItem, deadline: Instant, timeout: Duration, checked: Instant) -> Attempt {
        use Attempt::{LaunchFailed, NotNow, Settled};
        // ... then a slot, handed out in (group, order) order ...
        if !self.take_slot(it, deadline) {
            return Settled(false);
        }
        // ... then the cross-process launch lock, and check again under it: a manual "launch now", a CLI run
        // and the logon run can never both start the same program.
        let left = deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(60));
        let lock = match launch_lock(it, left) {
            Ok(l) => l,
            Err(e) => {
                self.give_slot();
                self.emit(it, ItemState::Blocked, e, None);
                return Settled(false);
            }
        };
        if let Err((state, why)) = self.still_wanted(it) {
            drop(lock);
            self.give_slot();
            self.emit(it, state, why, None);
            return Settled(false);
        }
        {
            match self.launcher.find_running(it) {
                Ok(Some((pid, path))) => {
                    drop(lock);
                    self.give_slot();
                    self.emit(it, ItemState::AlreadyRunning, path, (pid != 0).then_some(pid));
                    self.launcher.apply_limits_after(it, (pid != 0).then_some(pid));
                    return Settled(self.readiness(it, timeout));
                }
                Ok(None) => {}
                Err(e) => {
                    drop(lock);
                    self.give_slot();
                    self.emit(it, ItemState::Blocked, tf!("无法确认应用是否正在运行。为避免重复启动，未启动：{}", "Not started to avoid a second copy, because it's unclear whether the app is running: {}", e), None);
                    return Settled(false);
                }
            }
        }
        // It may have stood in line for a while: what it waits for must still hold.
        if checked.elapsed() > Duration::from_secs(5) && it.wait_for.iter().any(|c| !self.checker.check(c, deadline.saturating_duration_since(Instant::now())).0) {
            drop(lock);
            self.give_slot();
            return NotNow;
        }
        let cancelled = self.cancel.load(Ordering::Relaxed);
        if cancelled || Instant::now() >= deadline {
            drop(lock);
            self.give_slot();
            if cancelled {
                self.emit(it, ItemState::Cancelled, "", None);
            } else {
                self.emit(it, ItemState::TimedOut, t("等待超时，未启动", "Not started because the time limit was reached"), None);
            }
            return Settled(false);
        }
        self.emit(it, ItemState::Launching, "", None);
        let r = self.launcher.launch(it);
        drop(lock);
        self.give_slot();
        match r {
            Ok(l) => {
                self.emit(it, ItemState::Started, l.how, l.pid);
                self.launcher.apply_limits_after(it, l.pid);
            }
            Err(e) => return LaunchFailed(e),
        }
        Settled(self.readiness(it, timeout))
    }

    fn readiness(&self, it: &ManagedItem, timeout: Duration) -> bool {

        // 5. Readiness.
        if !it.ready_when.is_empty() {
            let rd = Instant::now() + timeout;
            if !self.wait_conditions(it, &it.ready_when, rd, ItemState::WaitingReady) {
                return false;
            }
            self.emit(it, ItemState::Ready, "", None);
            self.launcher.apply_limits_after(it, None);
        }
        true
    }

    /// Every condition must hold, and they must hold together: after each passed on its own, all are
    /// checked once more at the same moment (a proxy that went down meanwhile does not count).
    fn wait_conditions(&self, it: &ManagedItem, conds: &[Condition], deadline: Instant, waiting: ItemState) -> bool {
        loop {
            if !self.wait_each(it, conds, deadline, waiting) {
                return false;
            }
            if conds.len() <= 1 {
                return true;
            }
            let failed = conds.iter().find(|c| !self.checker.check(c, deadline.saturating_duration_since(Instant::now())).0);
            match failed {
                None if Instant::now() <= deadline => return true,
                None => {
                    self.emit(it, ItemState::TimedOut, t("未在限定时间内就绪", "Didn't become ready in time"), None);
                    return false;
                }
                Some(c) if Instant::now() >= deadline => {
                    self.emit(it, ItemState::TimedOut, tf!("条件不再满足：{}", "Condition no longer met: {}", c), None);
                    return false;
                }
                Some(_) => _ = self.sleep_until((Instant::now() + self.poll_max).min(deadline)),
            }
        }
    }

    fn wait_each(&self, it: &ManagedItem, conds: &[Condition], deadline: Instant, waiting: ItemState) -> bool {
        for c in conds {
            self.emit(it, waiting, c.to_string(), None);
            let mut streak = 0;
            let mut interval = self.poll_min;
            let mut patience = FIRST_TRY;
            loop {
                if self.cancel.load(Ordering::Relaxed) {
                    self.emit(it, ItemState::Cancelled, "", None);
                    return false;
                }
                let asked = Instant::now();
                let left = deadline.saturating_duration_since(asked);
                let (ok, detail) = self.checker.check(c, if c.kind == ConditionType::Url { web_budget(left, patience, interval) } else { left });
                if !ok {
                    patience = more_patience(patience, asked.elapsed());
                }
                // A probe that only answered after the deadline does not count.
                let late = Instant::now() > deadline;
                streak = if ok && !late { streak + 1 } else { 0 };
                if streak >= c.consecutive.max(1) {
                    break;
                }
                if late || Instant::now() >= deadline {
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

/// A run that is still going on, for a window that watches it. The final `persist` replaces this file.
pub fn save_progress(s: &Mutex<RunSummary>) {
    // Held while writing, so an older state never lands on top of a newer one.
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap();
    let (id, text) = {
        let s = s.lock().unwrap();
        (s.run_id.clone(), serde_json::to_string(&*s).unwrap_or_default())
    };
    let dir = paths::sessions_dir();
    let _ = std::fs::create_dir_all(&dir);
    let tmp = dir.join(format!("{id}.progress"));
    if std::fs::write(&tmp, text).is_err() || std::fs::rename(&tmp, dir.join(format!("{id}.json"))).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

pub fn load_run(id: &str) -> Option<RunSummary> {
    std::fs::read_to_string(paths::sessions_dir().join(format!("{id}.json"))).ok().and_then(|s| serde_json::from_str(&s).ok())
}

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
/// None when the logon time is unknown: then nothing is skipped (running programs are, as always).
pub fn autostart_marker() -> Option<std::path::PathBuf> {
    let logon = core::session::logon_time()?.format("%Y%m%d%H%M%S").to_string();
    Some(paths::sessions_dir().join(format!("auto-s{}-{}.done", core::session::current_id(), logon)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_loop_elsewhere_is_not_ours() {
        let item = |id: &str, needs: &[&str]| {
            let mut i = ManagedItem::new(id, Target { kind: TargetKind::Exe, path: "x.exe".into(), args: String::new(), work_dir: String::new(), ps_bypass: false, use_pwsh: false });
            (i.id, i.depends_on) = (id.into(), needs.iter().map(|s| s.to_string()).collect());
            i
        };
        let c = ManagedConfig { items: vec![item("a", &["b"]), item("b", &["a"]), item("c", &["d"]), item("d", &[]), item("e", &["a"])], ..Default::default() };
        let all = |_: &ManagedItem| true;
        let looped: Vec<_> = c.items.iter().filter(|i| c.in_loop(&i.id, &all)).map(|i| i.id.as_str()).collect();
        assert_eq!(looped, ["a", "b"]);
        let endless: Vec<_> = c.items.iter().filter(|i| c.meets_loop(&i.id, &all)).map(|i| i.id.as_str()).collect();
        assert_eq!(endless, ["a", "b", "e"]);
        // With "b" left out of the run, the loop is open.
        assert!(!c.meets_loop("e", &|i| i.id != "b"));
    }

    /// A small web server: answer number `n` (from 0) comes after `delay(n)`.
    fn slow_site(delay: fn(usize) -> Duration) -> Condition {
        use std::io::{Read, Write};
        let site = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("url http://127.0.0.1:{}/ expect=204", site.local_addr().unwrap().port());
        std::thread::spawn(move || {
            for (n, s) in site.incoming().flatten().enumerate() {
                std::thread::spawn(move || {
                    let mut s = s;
                    let _ = s.read(&mut [0; 2048]);
                    std::thread::sleep(delay(n));
                    let _ = s.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
                });
            }
        });
        Condition::parse(&url).unwrap()
    }

    fn time_to_ready(c: Condition) -> (bool, Duration) {
        let it = ManagedItem::new("x", Target { kind: TargetKind::Exe, path: "x.exe".into(), args: String::new(), work_dir: String::new(), ps_bypass: false, use_pwsh: false });
        let co = Coordinator::new(ManagedConfig::default(), Arc::new(SilentLauncher), Arc::new(NetChecker), chrono::Local::now(), "manual", "test");
        let start = Instant::now();
        (co.wait_each(&it, &[c], start + Duration::from_secs(25), ItemState::WaitingReady), start.elapsed())
    }

    #[test]
    fn a_first_try_that_hangs_does_not_hide_that_it_works() {
        let (ok, took) = time_to_ready(slow_site(|n| Duration::from_secs(if n == 0 { 20 } else { 0 })));
        assert!(ok && took < Duration::from_secs(4), "{ok} {took:?}");
    }

    #[test]
    fn a_slow_connection_still_counts() {
        let (ok, took) = time_to_ready(slow_site(|_| Duration::from_secs(5)));
        assert!(ok, "{took:?}");
    }

    #[test]
    fn managed_item_v061_json_backward_compat_and_validate() {
        let v061 = r#"{
            "schema_version": 1,
            "group_delays": {"High":0,"Medium":0,"Low":0,"Delayed":30},
            "max_concurrency": 4,
            "items": [{
                "id": "48fddfbfd405",
                "name": "OneDrive",
                "enabled": true,
                "group": "Delayed",
                "order": 0,
                "delay_seconds": 0,
                "target": {"kind":"Exe","path":"C:\\Program Files\\Microsoft OneDrive\\OneDrive.exe","args":"","work_dir":"","ps_bypass":false,"use_pwsh":false},
                "skip_if_running": true,
                "running_match": "",
                "depends_on": [],
                "wait_for": [],
                "ready_when": [],
                "timeout_seconds": 120,
                "auto_reclaim": false,
                "origin": null,
                "notes": ""
            }]
        }"#;
        let cfg: ManagedConfig = serde_json::from_str(v061).unwrap();
        assert_eq!(cfg.items.len(), 1);
        assert!(cfg.items[0].limits.is_default());
        assert!(cfg.items[0].limits.include_children);
        assert!(cfg.validate().is_empty());
        let reser = serde_json::to_string(&cfg).unwrap();
        assert!(!reser.contains("\"limits\""), "default limits must be omitted in serialized JSON: {reser}");

        // Invalid custom mask is caught by ManagedConfig::validate().
        let mut bad = cfg.clone();
        bad.items[0].limits.preset = crate::limits::LimitPreset::Custom;
        bad.items[0].limits.affinity = crate::limits::CpuAffinity::Mask(0);
        assert!(!bad.validate().is_empty());
    }

    #[test]
    fn include_children_false_never_attaches_tracking_job() {
        assert!(!should_attach_tracking_job(false, true));
        assert!(!should_attach_tracking_job(false, false));
        assert!(!should_attach_tracking_job(true, false));
        assert!(should_attach_tracking_job(true, true));
    }
}
