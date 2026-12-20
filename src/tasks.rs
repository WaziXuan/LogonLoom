//! Task Scheduler 2.0 through COM: list, read, enable/disable, run, register our own logon task.

use chrono::{DateTime, Local, NaiveDate, TimeZone};
use windows::Win32::Foundation::{VARIANT_BOOL, VARIANT_FALSE, VARIANT_TRUE};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::System::TaskScheduler::*;
use windows::Win32::System::Variant::VARIANT;
use windows::core::{Interface, BSTR};

pub const TRIGGER_BOOT: i32 = 8;
pub const TRIGGER_LOGON: i32 = 9;
pub const TRIGGER_DAILY: i32 = 2;
pub const TRIGGER_WEEKLY: i32 = 3;
pub const STATE_QUEUED: i32 = 2;
pub const STATE_RUNNING: i32 = 4;

pub fn com_init() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

fn vbool(b: bool) -> VARIANT_BOOL {
    if b { VARIANT_TRUE } else { VARIANT_FALSE }
}

pub fn connect() -> windows::core::Result<ITaskService> {
    com_init();
    unsafe {
        let svc: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
        let e = VARIANT::default();
        svc.Connect(&e, &e, &e, &e)?;
        Ok(svc)
    }
}

#[derive(Debug, Clone, Default)]
pub struct ExecAction {
    pub path: String,
    pub args: String,
    pub work_dir: String,
}

#[derive(Debug, Clone, Default)]
pub struct TaskInfo {
    pub path: String,
    pub name: String,
    pub enabled: bool,
    pub state: i32,
    pub last_run: Option<DateTime<Local>>,
    pub last_result: i32,
    pub next_run: Option<DateTime<Local>>,
    pub highest: bool,
    pub user_id: String,
    pub author: String,
    /// (type, enabled, delay ISO-8601, user id)
    pub triggers: Vec<(i32, bool, String, String)>,
    /// Repeats this often, in seconds (the shortest of its triggers).
    pub every: Option<u32>,
    pub exec_actions: Vec<ExecAction>,
    pub other_actions: usize,
}

impl TaskInfo {
    pub fn has_logon_or_boot(&self) -> bool {
        self.triggers.iter().any(|t| t.0 == TRIGGER_LOGON || t.0 == TRIGGER_BOOT)
    }
    pub fn logon_or_boot_delay(&self) -> Option<String> {
        self.triggers.iter().find(|t| (t.0 == TRIGGER_LOGON || t.0 == TRIGGER_BOOT) && !t.2.is_empty()).map(|t| t.2.clone())
    }
}

/// Why the startup plan cannot have this task (None: it can). It must run when this user signs in,
/// and must be on: Windows runs a disabled task for nobody, not even on request.
pub fn plan_block(ti: &TaskInfo) -> Option<&'static str> {
    use crate::core::{session, t};
    let me = session::token_sid();
    let other = |who: &str| {
        let who = who.trim();
        ["S-1-5-18", "S-1-5-19", "S-1-5-20"].contains(&who) || !who.is_empty() && me.is_some() && session::sid_of(who).is_some_and(|s| Some(s) != me)
    };
    let mut logon = ti.triggers.iter().filter(|x| x.0 == TRIGGER_LOGON && x.1).peekable();
    if logon.peek().is_none() {
        Some(t("此任务不在登录时运行。", "This task doesn't run at sign-in."))
    } else if !ti.enabled {
        Some(t("此任务已禁用。请先启用，然后添加。", "This task is disabled. Enable it first, then add it."))
    } else if other(&ti.user_id) || logon.all(|x| other(&x.3)) {
        Some(t("此任务属于其他帐户。", "This task belongs to another account."))
    } else {
        None
    }
}

/// Will Windows start this task at sign-in by itself?
pub fn starts_at_logon(path: &str) -> bool {
    // Unreadable counts as yes: waiting a little costs less than running it twice.
    find(path).is_none_or(|ti| ti.enabled && ti.triggers.iter().any(|x| x.0 == TRIGGER_LOGON && x.1))
}

/// Has it run since this sign-in? (A script may be done long before its turn in the plan.)
pub fn ran_since_logon(path: &str) -> bool {
    match (find(path).and_then(|ti| ti.last_run), crate::core::session::logon_time()) {
        (Some(ran), Some(logon)) => ran >= logon - chrono::Duration::seconds(2),
        _ => false,
    }
}

/// Some programs end their task's name with the user's SID; nobody needs to read that.
pub fn short_name(name: &str) -> &str {
    match name.find("S-1-5-21-") {
        Some(i) if i > 0 && name[i + 9..].bytes().all(|b| b.is_ascii_digit() || b == b'-') => match name[..i].trim_end_matches(['_', '-', ' ', '.']) {
            "" => name,
            s => s,
        },
        _ => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_without_the_sid() {
        assert_eq!(short_name("GHelper_S-1-5-21-1111111111-222222222-3333333333-1001"), "GHelper");
        assert_eq!(short_name("S-1-5-21-1-2-3"), "S-1-5-21-1-2-3");
        assert_eq!(short_name("Backup S-1-5-21-x"), "Backup S-1-5-21-x");
        assert_eq!(short_name("GHelperCharge"), "GHelperCharge");
    }

    #[test]
    fn which_tasks_the_plan_can_have() {
        let me = crate::core::session::user_name();
        let task = |enabled, kind, on, user: &str| TaskInfo { enabled, user_id: user.into(), triggers: vec![(kind, on, "PT1S".into(), String::new())], ..Default::default() };
        assert_eq!(plan_block(&task(true, TRIGGER_LOGON, true, &me)), None);
        assert_eq!(plan_block(&task(true, TRIGGER_LOGON, true, "")), None);
        for no in [task(false, TRIGGER_LOGON, true, &me), task(true, TRIGGER_BOOT, true, &me), task(true, TRIGGER_LOGON, false, &me), task(true, TRIGGER_LOGON, true, "S-1-5-18"), task(true, TRIGGER_LOGON, true, "SYSTEM")] {
            assert!(plan_block(&no).is_some(), "{no:?}");
        }
    }
}

/// OLE automation DATE (days since 1899-12-30, local) to a timestamp.
fn ole_date(d: f64) -> Option<DateTime<Local>> {
    if d <= 1.0 {
        return None;
    }
    let base = NaiveDate::from_ymd_opt(1899, 12, 30)?.and_hms_opt(0, 0, 0)?;
    let t = base + chrono::Duration::milliseconds((d * 86_400_000.0).round() as i64);
    // "Never run" is reported as 1999-11-30.
    if t.date() == NaiveDate::from_ymd_opt(1999, 11, 30)? {
        return None;
    }
    Local.from_local_datetime(&t).earliest()
}

fn bstr_get(f: impl FnOnce(*mut BSTR) -> windows::core::Result<()>) -> String {
    let mut b = BSTR::new();
    if f(&mut b).is_ok() { String::from_utf16_lossy(&b) } else { String::new() }
}

pub fn read(t: &IRegisteredTask) -> TaskInfo {
    let mut info = TaskInfo::default();
    unsafe {
        info.path = t.Path().map(|b| String::from_utf16_lossy(&b)).unwrap_or_default();
        info.name = t.Name().map(|b| String::from_utf16_lossy(&b)).unwrap_or_default();
        info.enabled = t.Enabled().map(|v| v.as_bool()).unwrap_or(false);
        info.state = t.State().map(|s| s.0).unwrap_or(0);
        info.last_run = t.LastRunTime().ok().and_then(ole_date);
        info.last_result = t.LastTaskResult().unwrap_or(0);
        info.next_run = t.NextRunTime().ok().and_then(ole_date);
        let Ok(def) = t.Definition() else { return info };
        if let Ok(p) = def.Principal() {
            let mut rl = TASK_RUNLEVEL_TYPE::default();
            if p.RunLevel(&mut rl).is_ok() {
                info.highest = rl == TASK_RUNLEVEL_HIGHEST;
            }
            info.user_id = bstr_get(|b| p.UserId(b));
        }
        if let Ok(ri) = def.RegistrationInfo() {
            info.author = bstr_get(|b| ri.Author(b));
        }
        if let Ok(tc) = def.Triggers() {
            let mut n = 0;
            let _ = tc.Count(&mut n);
            for i in 1..=n {
                let Ok(tr) = tc.get_Item(i) else { continue };
                let mut ty = TASK_TRIGGER_TYPE2::default();
                let _ = tr.Type(&mut ty);
                let mut en = VARIANT_BOOL::default();
                let _ = tr.Enabled(&mut en);
                if en.as_bool() && let Ok(rep) = tr.Repetition() {
                    let s = parse_duration(&bstr_get(|b| rep.Interval(b))).map(|d| d.as_secs() as u32).filter(|s| *s > 0);
                    info.every = [info.every, s].into_iter().flatten().min();
                }
                let (delay, user) = if let Ok(lt) = tr.cast::<ILogonTrigger>() {
                    (bstr_get(|b| lt.Delay(b)), bstr_get(|b| lt.UserId(b)))
                } else if let Ok(bt) = tr.cast::<IBootTrigger>() {
                    (bstr_get(|b| bt.Delay(b)), String::new())
                } else {
                    (String::new(), String::new())
                };
                info.triggers.push((ty.0, en.as_bool(), delay, user));
            }
        }
        if let Ok(ac) = def.Actions() {
            let mut n = 0;
            let _ = ac.Count(&mut n);
            for i in 1..=n {
                let Ok(a) = ac.get_Item(i) else { continue };
                match a.cast::<IExecAction>() {
                    Ok(x) => info.exec_actions.push(ExecAction {
                        path: bstr_get(|b| x.Path(b)),
                        args: bstr_get(|b| x.Arguments(b)),
                        work_dir: bstr_get(|b| x.WorkingDirectory(b)),
                    }),
                    Err(_) => info.other_actions += 1,
                }
            }
        }
    }
    info
}

/// Every registered task, including hidden ones, recursively; of `\Microsoft\…` only those that run at
/// boot or logon.
pub fn all() -> windows::core::Result<Vec<TaskInfo>> {
    let svc = connect()?;
    let mut out = vec![];
    unsafe {
        let root = svc.GetFolder(&BSTR::from("\\"))?;
        walk(&root, &mut out);
    }
    Ok(out)
}

fn starts_with_pc(t: &IRegisteredTask) -> bool {
    unsafe {
        let Ok(tc) = t.Definition().and_then(|d| d.Triggers()) else { return true };
        let mut n = 0;
        let _ = tc.Count(&mut n);
        (1..=n).any(|i| {
            let mut ty = TASK_TRIGGER_TYPE2::default();
            tc.get_Item(i).and_then(|tr| tr.Type(&mut ty)).is_err() || ty.0 == TRIGGER_LOGON || ty.0 == TRIGGER_BOOT
        })
    }
}

unsafe fn walk(folder: &ITaskFolder, out: &mut Vec<TaskInfo>) {
    unsafe {
        let ms = folder.Path().map(|p| format!("{}\\", String::from_utf16_lossy(&p).to_lowercase()).starts_with(r"\microsoft\")).unwrap_or(false);
        if let Ok(tasks) = folder.GetTasks(TASK_ENUM_HIDDEN.0) {
            let n = tasks.Count().unwrap_or(0);
            for i in 1..=n {
                if let Ok(t) = tasks.get_Item(&VARIANT::from(i)) {
                    // Windows ships hundreds of tasks; the ones that do not start with the PC are not read in full.
                    if ms && !starts_with_pc(&t) {
                        continue;
                    }
                    out.push(read(&t));
                }
            }
        }
        if let Ok(subs) = folder.GetFolders(0) {
            let n = subs.Count().unwrap_or(0);
            for i in 1..=n {
                if let Ok(f) = subs.get_Item(&VARIANT::from(i)) {
                    walk(&f, out);
                }
            }
        }
    }
}

pub fn get(path: &str) -> windows::core::Result<IRegisteredTask> {
    let svc = connect()?;
    unsafe {
        let (dir, name) = split_path(path);
        let f = svc.GetFolder(&BSTR::from(dir.as_str()))?;
        f.GetTask(&BSTR::from(name.as_str()))
    }
}

fn split_path(path: &str) -> (String, String) {
    let p = if path.starts_with('\\') { path.to_string() } else { format!("\\{path}") };
    match p.rfind('\\') {
        Some(0) => ("\\".into(), p[1..].to_string()),
        Some(i) => (p[..i].to_string(), p[i + 1..].to_string()),
        None => ("\\".into(), p),
    }
}

pub fn find(path: &str) -> Option<TaskInfo> {
    get(path).ok().map(|t| read(&t))
}

/// Like `find`, but "could not tell" is an error and never "there is no such task".
pub fn look_up(path: &str) -> Result<Option<TaskInfo>, String> {
    match get(path) {
        Ok(t) => Ok(Some(read(&t))),
        // File or folder not found.
        Err(e) if [0x8007_0002, 0x8007_0003].contains(&(e.code().0 as u32)) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// When a trigger of this type fires.
pub fn trigger_text(ty: i32) -> String {
    use crate::core::t;
    match ty {
        TRIGGER_LOGON => t("登录时", "at sign-in").into(),
        TRIGGER_BOOT => t("开机时", "at startup").into(),
        1 => t("一次", "once").into(),
        TRIGGER_DAILY => t("每天", "daily").into(),
        TRIGGER_WEEKLY => t("每周", "weekly").into(),
        0 => t("事件", "event").into(),
        6 => t("空闲时", "idle").into(),
        7 => t("注册时", "on registration").into(),
        11 => t("会话变化", "session change").into(),
        x => format!("#{x}"),
    }
}

/// When a task runs, in a few words.
pub fn when_text(ti: &TaskInfo) -> String {
    let mut v: Vec<String> = vec![];
    for x in ti.triggers.iter().filter(|x| x.1) {
        let s = trigger_text(x.0);
        // "Once, then every 5 minutes" is how Windows says "every 5 minutes".
        if !v.contains(&s) && !(x.0 == 1 && ti.every.is_some()) {
            v.push(s);
        }
    }
    if let Some(s) = ti.every {
        v.push(match s {
            s if s % 3600 == 0 => crate::tf!("每 {} 小时", "every {} h", s / 3600),
            s => crate::tf!("每 {} 分钟", "every {} min", s.div_ceil(60)),
        });
    }
    v.join(crate::core::t("、", ", "))
}

pub fn get_enabled(path: &str) -> windows::core::Result<bool> {
    unsafe { Ok(get(path)?.Enabled()?.as_bool()) }
}

pub fn set_enabled(path: &str, enabled: bool) -> windows::core::Result<()> {
    unsafe { get(path)?.SetEnabled(vbool(enabled)) }
}

/// Would Task Scheduler refuse a change by this user? A hint for the window (the attempt decides):
/// a task's permissions are those of its file. Opened for writing, never written.
pub fn write_refused(path: &str) -> bool {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let f = format!(r"{root}\System32\Tasks\{}", path.trim_start_matches('\\'));
    std::fs::OpenOptions::new().write(true).open(f).is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
}

/// Is an instance running now? Err = could not tell.
pub fn is_running(path: &str) -> Result<bool, String> {
    unsafe { get(path).and_then(|t| t.State()).map(|s| s == TASK_STATE_RUNNING || s == TASK_STATE_QUEUED).map_err(|e| e.to_string()) }
}

/// Run a task only when that cannot stop or duplicate a running instance:
/// refuses "stop the existing instance" tasks, and skips when an instance already runs.
pub fn run_safely(path: &str) -> Result<(), String> {
    unsafe {
        let task = get(path).map_err(|e| e.to_string())?;
        if task.Enabled().is_ok_and(|v| !v.as_bool()) {
            return Err(crate::core::t("此计划任务已禁用，因此无法运行。请在“启动应用”中启用。", "The task is disabled, so it can't run. Enable it in Startup apps.").into());
        }
        let policy = task.Definition().and_then(|d| d.Settings()).and_then(|s| { let mut p = TASK_INSTANCES_PARALLEL; s.MultipleInstances(&mut p).map(|_| p) }).map_err(|e| e.to_string())?;
        if policy == TASK_INSTANCES_STOP_EXISTING {
            return Err(crate::core::t("此计划任务设置为“停止现有实例”，可能会重启正在运行的应用，因此未运行。请将任务的“如果此任务已经运行，以下规则适用”改为“请勿启动新实例”。", "This task is set to stop the existing instance, which could restart a running app, so it wasn't run. Set the task's rule to Do not start a new instance.").into());
        }
        if matches!(task.State().map_err(|e| e.to_string())?, TASK_STATE_RUNNING | TASK_STATE_QUEUED) {
            return Err(crate::core::t("此计划任务正在运行", "The task is already running").into());
        }
        task.Run(&VARIANT::default()).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn run(path: &str) -> windows::core::Result<()> {
    unsafe {
        get(path)?.Run(&VARIANT::default())?;
    }
    Ok(())
}

/// Human description of a task's last result code.
pub fn result_text(code: i32) -> String {
    match code as u32 {
        0 => crate::core::t("成功", "OK").into(),
        0x41300 => crate::core::t("就绪", "ready").into(),
        0x41301 => crate::core::t("正在运行", "Running").into(),
        0x41303 => crate::core::t("尚未运行", "Has not run yet").into(),
        0x41306 => crate::core::t("已终止", "Terminated").into(),
        0x8004131F => crate::core::t("已有实例正在运行", "An instance is already running").into(),
        0x800710E0 => crate::core::t("Windows 未启动此任务（已在运行，或不满足运行条件）", "Windows didn't start the task (already running, or its conditions aren't met)").into(),
        0xC000013A => crate::core::t("已通过 Ctrl+C 终止", "Ended by Ctrl+C").into(),
        0x80070002 => crate::core::t("找不到文件", "File not found").into(),
        0x80070005 => crate::core::t("拒绝访问", "Access denied").into(),
        c => format!("0x{c:08X}"),
    }
}

/// Not a failure: what Task Scheduler itself says about a task that is ready, running, disabled, without
/// triggers and so on (0x41306 between them is "terminated"), and "an instance is running already".
pub fn is_failure(code: i32) -> bool {
    !matches!(code as u32, 0 | 0x41300..=0x41305 | 0x41307 | 0x41308 | 0x41325 | 0x8004131F)
}

/// Parse an ISO-8601 duration like PT30S, PT1M30S, P1D.
pub fn parse_duration(s: &str) -> Option<std::time::Duration> {
    let s = s.trim();
    let rest = s.strip_prefix('P')?;
    let (date, time) = match rest.find('T') {
        Some(i) => (&rest[..i], &rest[i + 1..]),
        None => (rest, ""),
    };
    let mut secs = 0f64;
    let mut num = String::new();
    for c in date.chars() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
        } else {
            let v: f64 = num.parse().ok()?;
            num.clear();
            secs += v * match c { 'Y' => 365.0 * 86400.0, 'M' => 30.0 * 86400.0, 'W' => 7.0 * 86400.0, 'D' => 86400.0, _ => return None };
        }
    }
    for c in time.chars() {
        if c.is_ascii_digit() || c == '.' {
            num.push(c);
        } else {
            let v: f64 = num.parse().ok()?;
            num.clear();
            secs += v * match c { 'H' => 3600.0, 'M' => 60.0, 'S' => 1.0, _ => return None };
        }
    }
    Some(std::time::Duration::from_secs_f64(secs))
}

// ---------------------------------------------------------------- our own logon task

pub struct SelfTaskSpec<'a> {
    pub name: &'a str,
    pub exe: &'a str,
    pub args: &'a str,
    pub user: &'a str,
    pub description: &'a str,
}

/// Per-user logon task, normal privileges, no delay, normal priority, no time limit.
pub fn register_logon_task(spec: &SelfTaskSpec) -> windows::core::Result<()> {
    let svc = connect()?;
    unsafe {
        let def = svc.NewTask(0)?;
        let ri = def.RegistrationInfo()?;
        ri.SetDescription(&BSTR::from(spec.description))?;
        ri.SetAuthor(&BSTR::from(spec.user))?;
        let p = def.Principal()?;
        p.SetUserId(&BSTR::from(spec.user))?;
        p.SetLogonType(TASK_LOGON_INTERACTIVE_TOKEN)?;
        p.SetRunLevel(TASK_RUNLEVEL_LUA)?;
        let s = def.Settings()?;
        s.SetEnabled(VARIANT_TRUE)?;
        s.SetDisallowStartIfOnBatteries(VARIANT_FALSE)?;
        s.SetStopIfGoingOnBatteries(VARIANT_FALSE)?;
        s.SetExecutionTimeLimit(&BSTR::from("PT0S"))?;
        s.SetMultipleInstances(TASK_INSTANCES_IGNORE_NEW)?;
        // Default 7 (below normal) would be inherited by every program we start.
        s.SetPriority(5)?;
        s.SetRestartCount(3)?;
        s.SetRestartInterval(&BSTR::from("PT1M"))?;
        s.SetStartWhenAvailable(VARIANT_FALSE)?;
        let tr = def.Triggers()?.Create(TASK_TRIGGER_LOGON)?;
        let lt: ILogonTrigger = tr.cast()?;
        lt.SetUserId(&BSTR::from(spec.user))?;
        lt.SetEnabled(VARIANT_TRUE)?;
        let a = def.Actions()?.Create(TASK_ACTION_EXEC)?;
        let x: IExecAction = a.cast()?;
        x.SetPath(&BSTR::from(spec.exe))?;
        x.SetArguments(&BSTR::from(spec.args))?;
        if let Some(d) = std::path::Path::new(spec.exe).parent() {
            x.SetWorkingDirectory(&BSTR::from(d.to_string_lossy().as_ref()))?;
        }
        let root = svc.GetFolder(&BSTR::from("\\"))?;
        let e = VARIANT::default();
        root.RegisterTaskDefinition(&BSTR::from(spec.name), &def, TASK_CREATE_OR_UPDATE.0, &e, &e, TASK_LOGON_INTERACTIVE_TOKEN, &e)?;
    }
    Ok(())
}

pub fn delete_task(path: &str) -> windows::core::Result<()> {
    let svc = connect()?;
    let (dir, name) = split_path(path);
    unsafe {
        let f = svc.GetFolder(&BSTR::from(dir.as_str()))?;
        f.DeleteTask(&BSTR::from(name.as_str()), 0)
    }
}
