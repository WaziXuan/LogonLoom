#![windows_subsystem = "windows"]
//! LogonLoom

pub mod apps;
pub mod changes;
pub mod core;
pub mod elevate;
pub mod icon;
pub mod inventory;
pub mod limits;
pub mod orchestrate;
pub mod scripts;
pub mod selftest;
pub mod shot;
pub mod takeover;
pub mod tasks;
pub mod tray;
pub mod ui;
pub mod update;
pub mod watch;

use std::sync::Arc;

use crate::core::{paths, AppConfig};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

fn usage() -> &'static str {
    "LogonLoom {ver}
用法 / usage:
  logonloom                 托盘（已在运行则打开管理窗口） / tray
  logonloom --autostart     登录任务用：按编排启动后留在托盘 / used by the logon task
  logonloom --launch-managed [名字...]  立即按编排启动 / launch managed items now
  logonloom --check [--json]  只读检查：程序是否在运行、是否就绪、资源限制与登录任务（不启动任何东西） / read-only health check
  logonloom --apply-limits [名字...] [--json]  立即对运行中的已纳管程序应用资源限制（不启动新程序） / apply limits to running managed apps
  logonloom --ui            只打开管理窗口 / open the window only
  logonloom --scan [--json] [--verify]  列出所有自启项 / list autostart entries
  logonloom --install-task | --uninstall-task [--force]
  logonloom --auto-update on|off  自动安装更新 / install updates without asking
  logonloom --selftest      自检（只在临时目录和测试项上操作） / self-test"
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // First of all: the helper may run under an administrator's account and leaves no traces there.
    if args.first().map(String::as_str) == Some(elevate::ARG) {
        tasks::com_init();
        std::process::exit(elevate::serve(args.get(1).map(String::as_str).unwrap_or("")));
    }
    if args.first().map(String::as_str) == Some("--version") {
        // For programs to read (an update asks the new file): attaching a console could redirect it.
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), "{VERSION}");
        std::process::exit(0);
    }
    core::build_id();
    paths::ensure();
    let cfg = AppConfig::load();
    core::set_english(cfg.english);
    let first = args.first().map(String::as_str).unwrap_or("");
    if first != "--ui" {
        tasks::com_init();
    }
    let code = match first {
        "--scan" => {
            core::attach_console();
            cli_scan(args.iter().any(|a| a == "--json"), args.iter().any(|a| a == "--verify"));
            0
        }
        "--selftest" => {
            core::attach_console();
            selftest::run(args.get(1).map(String::as_str))
        }
        "--install-task" => {
            core::attach_console();
            report(takeover::install_self_task())
        }
        "--uninstall-task" => {
            core::attach_console();
            report(takeover::uninstall_self_task(args.iter().any(|a| a == "--force")))
        }
        "--launch-managed" => {
            core::attach_console();
            let run_id = args[1..].iter().find_map(|a| a.strip_prefix("--run-id=")).map(str::to_string);
            let only: Vec<String> = args[1..].iter().filter(|a| !a.starts_with("--run-id=")).cloned().collect();
            // An automatic update waits until this is done.
            core::hold("Runner");
            match launch_now(if only.is_empty() { None } else { Some(only) }, run_id) {
                Ok(s) if s.last.values().any(|x| x.is_bad()) => 2,
                Ok(_) => 0,
                Err(e) => {
                    eprintln!("{e}");
                    1
                }
            }
        }
        "--check" => {
            core::attach_console();
            cli_check(args[1..].iter().any(|a| a == "--json"))
        }
        "--apply-limits" => {
            core::attach_console();
            cli_apply_limits(&args[1..])
        }
        "--auto-update" => {
            core::attach_console();
            report(match args.get(1).map(String::as_str) {
                Some(v @ ("on" | "off")) => AppConfig::update(|c| c.auto_update = v == "on").map(|_| ()),
                _ => Err("--auto-update on|off".into()),
            })
        }
        "--sleep" => {
            // Harmless long-running stand-in used by the self-test (optionally spawns one child in the same Job).
            let secs = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(5);
            let mut child = if args.iter().any(|a| a == "--spawn-child") {
                use std::os::windows::process::CommandExt;
                std::process::Command::new(paths::exe())
                    .args(["--sleep", &secs.to_string()])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .creation_flags(0x0800_0000)
                    .spawn()
                    .ok()
            } else {
                None
            };
            std::thread::sleep(std::time::Duration::from_secs(secs));
            if let Some(ref mut c) = child {
                let _ = c.kill();
                let _ = c.wait();
            }
            0
        }
        "--make-icon" => {
            core::attach_console();
            report(icon::write_ico(std::path::Path::new(args.get(1).map(String::as_str).unwrap_or("assets/logonloom.ico"))).map_err(|e| e.to_string()))
        }
        "--take" => {
            core::attach_console();
            report(cli_take(&args[1..]))
        }
        "--ui" => {
            let shot = args.iter().position(|a| a == "--shot").and_then(|i| args.get(i + 1)).map(std::path::PathBuf::from);
            let opt = |k: &str| args.iter().find_map(|a| a.strip_prefix(k).map(str::to_string));
            ui::run(ui::Options { shot, theme: opt("--theme="), size: opt("--size="), tab: opt("--tab="), play: opt("--play=").zip(opt("--root=")), after: opt("--after=").and_then(|p| p.parse().ok()), glass: args.iter().any(|a| a == "--glass") });
            0
        }
        "--menu-demo" => tray::menu_demo(),
        "--help" | "-h" | "/?" => {
            core::attach_console();
            println!("{}", usage().replace("{ver}", VERSION));
            0
        }
        _ => tray::run(first == "--autostart"),
    };
    std::process::exit(code);
}

/// Read-only: nothing is launched or changed.
fn cli_check(json: bool) -> i32 {
    use orchestrate::{Checker, Launcher};
    use serde::Serialize;

    #[derive(Serialize)]
    struct ReadyCheckJson {
        condition: String,
        ok: bool,
        detail: String,
    }
    #[derive(Serialize)]
    struct CheckItemJson {
        id: String,
        name: String,
        enabled: bool,
        pending: bool,
        running: bool,
        running_pid: Option<u32>,
        windows_entry: String,
        ready_checks: Vec<ReadyCheckJson>,
        limits: Option<limits::ItemLimitsCheckJson>,
    }
    #[derive(Serialize)]
    struct CheckScriptJson {
        name: String,
        state: String,
        detail: String,
    }
    #[derive(Serialize)]
    struct CheckReportJson {
        version: String,
        logon_task_ok: bool,
        logon_task_problem: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        config_error: Option<String>,
        cpu_topology: limits::TopologyJson,
        items: Vec<CheckItemJson>,
        scripts: Vec<CheckScriptJson>,
    }

    let topo = limits::topology();
    let mut bad = false;
    let mut config_error = None;
    let mut items_json: Vec<CheckItemJson> = vec![];

    match orchestrate::ManagedConfig::try_load() {
        Err(e) => {
            if !json {
                println!("config: {e}");
            }
            config_error = Some(e);
            bad = true;
        }
        Ok(m) => {
            let limits_map = limits::inspect_config_limits(&m, None).unwrap_or_default();
            for it in &m.items {
                let known = !it.running_match.trim().is_empty()
                    || it.target.kind == orchestrate::TargetKind::Task
                    || orchestrate::resolve_exe(&it.target).is_some_and(|x| !core::procs::is_generic_host(&x));
                let (running, running_pid, run_text) = match orchestrate::SilentLauncher.find_running(it) {
                    Ok(Some((pid, path))) => (true, (pid != 0).then_some(pid), format!("running pid {pid}  {path}")),
                    Ok(None) if !known => (false, None, "cannot be recognised (a script; add a match rule)".into()),
                    Ok(None) => {
                        // A task may simply have finished.
                        bad |= it.enabled && it.target.kind != orchestrate::TargetKind::Task;
                        (false, None, "not running".into())
                    }
                    Err(e) => {
                        bad |= it.enabled;
                        (false, None, format!("unknown: {e}"))
                    }
                };
                let (win_code, win_text) = match it.origin.as_ref().map(|o| changes::read_like(&o.original)) {
                    None => ("custom".to_string(), "custom item".to_string()),
                    Some(Ok(s)) if s.is_enabled() => {
                        bad |= it.enabled;
                        ("on".to_string(), "Windows entry ON (would start twice)".to_string())
                    }
                    Some(Ok(_)) => ("off".to_string(), "Windows entry off".to_string()),
                    Some(Err(e)) => {
                        bad = true;
                        ("unreadable".to_string(), format!("Windows entry unreadable: {e}"))
                    }
                };
                bad |= it.pending;
                if !json {
                    println!("{}  enabled={} pending={}  {run_text}  |  {win_text}", it.name, it.enabled, it.pending);
                }
                let mut ready_checks = vec![];
                for c in &it.ready_when {
                    let (ok, d) = orchestrate::NetChecker.check(c, std::time::Duration::from_secs(8));
                    bad |= !ok && it.enabled;
                    if !json {
                        println!("  {} {c}  {d}", if ok { "ok  " } else { "FAIL" });
                    }
                    ready_checks.push(ReadyCheckJson {
                        condition: c.to_string(),
                        ok,
                        detail: d,
                    });
                }
                let item_limits = limits_map.get(&it.id).cloned();
                if !json && it.limits.preset != limits::LimitPreset::None {
                    let summary = limits::format_summary_line(&it.limits, topo);
                    if let Some(ref info) = item_limits {
                        let total = info.matched_processes.len();
                        let ok_n = info.matched_processes.iter().filter(|p| p.compliant).count();
                        let denied_n = info.matched_processes.iter().filter(|p| p.access_denied).count();
                        println!("  limits: {summary}  ({total} matched, {ok_n} compliant, {denied_n} access_denied)");
                    } else {
                        println!("  limits: {summary}");
                    }
                }
                if json {
                    items_json.push(CheckItemJson {
                        id: it.id.clone(),
                        name: it.name.clone(),
                        enabled: it.enabled,
                        pending: it.pending,
                        running,
                        running_pid,
                        windows_entry: win_code,
                        ready_checks,
                        limits: item_limits,
                    });
                }
            }
        }
    }

    // Only told: a script that failed says nothing about the startup plan.
    let notes = scripts::Notes::load();
    let mut scripts_json = vec![];
    for s in scripts::Config::load().scripts {
        let r = scripts::look(&s, &notes);
        let detail = r.detail.replace('\n', " ");
        if !json {
            println!("script {}  {:?}  {}", s.name, r.state, detail);
        } else {
            scripts_json.push(CheckScriptJson {
                name: s.name,
                state: format!("{:?}", r.state),
                detail,
            });
        }
    }

    let logon_task_problem = takeover::self_task_problem();
    let logon_task_ok = logon_task_problem.is_none();
    if let Some(ref p) = logon_task_problem {
        bad = true;
        if !json {
            println!("logon task: {p}");
        }
    } else if !json {
        println!("logon task: ok");
    }

    if json {
        let report = CheckReportJson {
            version: VERSION.to_string(),
            logon_task_ok,
            logon_task_problem,
            config_error,
            cpu_topology: limits::TopologyJson::from_topology(topo),
            items: items_json,
            scripts: scripts_json,
        };
        println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
    }
    if bad { 2 } else { 0 }
}

/// Apply configured resource limits to currently running processes of managed items (never launches apps).
fn cli_apply_limits(a: &[String]) -> i32 {
    use serde::Serialize;

    #[derive(Serialize)]
    struct ApplyErrorJson {
        ok: bool,
        error: String,
    }
    #[derive(Serialize)]
    struct ApplyOutputJson {
        version: String,
        ok: bool,
        items: Vec<limits::ItemApplyReport>,
    }

    let json = a.iter().any(|x| x == "--json");
    let fail = |msg: String| -> i32 {
        if json {
            println!("{}", serde_json::to_string_pretty(&ApplyErrorJson { ok: false, error: msg }).unwrap_or_default());
        } else {
            eprintln!("{msg}");
        }
        1
    };

    if elevate::raised() {
        return fail(tray::raised_text().into());
    }

    let m = match orchestrate::ManagedConfig::try_load() {
        Ok(m) => m,
        Err(e) => return fail(e),
    };

    let names: Vec<&String> = a.iter().filter(|x| x.as_str() != "--json").collect();
    let only_ids: Option<std::collections::HashSet<String>> = if names.is_empty() {
        None
    } else {
        let mut set = std::collections::HashSet::new();
        for k in names {
            match m.resolve(k) {
                Some(it) => {
                    set.insert(it.id.clone());
                }
                None => return fail(format!("no managed item '{k}'")),
            }
        }
        Some(set)
    };

    // Coordinate with any running resident tray BEFORE applying so it can update/widen tracking Job
    // Object limits first (preventing ERROR_INVALID_PARAMETER on SetProcessAffinityMask).
    let has_tray = tray::find_tray().is_some();
    if has_tray {
        limits::notify_tray_limits_changed();
        std::thread::sleep(std::time::Duration::from_millis(180));
    }

    let mut cache = limits::PathCache::new();
    let mut reports = match limits::apply_config_limits(&m, only_ids.as_ref(), None, &mut cache) {
        Ok(r) => r,
        Err(e) => return fail(e),
    };

    // If a resident tray was still mid-update and any process failed, retry once after a short pause.
    if has_tray && reports.iter().any(|r| r.failed > 0) {
        std::thread::sleep(std::time::Duration::from_millis(200));
        if let Ok(retry) = limits::apply_config_limits(&m, only_ids.as_ref(), None, &mut cache) {
            reports = retry;
        }
    }

    // Wake the resident tray for the same root/test dir so its state stays synchronized.
    limits::notify_tray_limits_changed();

    let any_failed = reports.iter().any(|r| r.failed > 0);
    if json {
        let out = ApplyOutputJson {
            version: VERSION.to_string(),
            ok: !any_failed,
            items: reports,
        };
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    } else if reports.is_empty() {
        println!("no enabled managed items with effective resource limits");
    } else {
        for r in &reports {
            println!(
                "{}  preset={:?}  applied={} already_compliant={} access_denied={} failed={}",
                r.name, r.preset, r.applied, r.already_compliant, r.access_denied, r.failed
            );
            for p in &r.processes {
                println!("  pid {}  {}  ({:?}) -> {:?}", p.pid, p.name, p.match_reason, p.outcome);
            }
        }
    }
    if any_failed { 2 } else { 0 }
}

fn report(r: Result<(), String>) -> i32 {
    match r {
        Ok(()) => {
            println!("OK");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

pub fn scan_now(verify: bool) -> inventory::ScanResult {
    let cfg = AppConfig::load();
    let m = orchestrate::ManagedConfig::load();
    inventory::scan(&inventory::ScanOptions { verify_signatures: verify, mine_ids: &cfg.mine_ids, managed_origin_ids: &m.origin_ids() })
}

fn cli_scan(json: bool, verify: bool) {
    let r = scan_now(verify);
    if json {
        println!("{}", serde_json::to_string_pretty(&r.entries).unwrap_or_default());
        return;
    }
    for e in &r.entries {
        println!(
            "{:<10} {:<8} {:<9} {:<34} {}{}",
            format!("{:?}", e.tier),
            format!("{:?}", e.state),
            format!("{:?}", e.kind),
            e.name.chars().take(34).collect::<String>(),
            e.raw_command.chars().take(110).collect::<String>(),
            if e.health_note.is_empty() { String::new() } else { format!("   ⚠ {}", e.health_note) }
        );
    }
    println!("-- {} entries in {} ms; errors: {:?}", r.entries.len(), r.took_ms, r.errors);
}

/// `--take <entry id> [--group High|Medium|Low|Delayed] [--delay N] [--direct] [--ready "<condition>"]... [--reclaim]`
/// `--direct` starts the shortcut's program itself, so the item keeps working even if the program deletes its shortcut.
fn cli_take(a: &[String]) -> Result<(), String> {
    let id = a.first().ok_or("--take <entry id>")?.to_lowercase();
    let mut group = orchestrate::Group::Medium;
    let (mut delay, mut direct, mut reclaim, mut ready) = (0u32, false, false, vec![]);
    let mut i = 1;
    while i < a.len() {
        match a[i].as_str() {
            "--group" => {
                i += 1;
                group = match a.get(i).map(|s| s.to_lowercase()).as_deref() {
                    Some("high") => orchestrate::Group::High,
                    Some("low") => orchestrate::Group::Low,
                    Some("delayed") => orchestrate::Group::Delayed,
                    _ => orchestrate::Group::Medium,
                };
            }
            "--delay" => {
                i += 1;
                delay = a.get(i).and_then(|s| s.parse().ok()).ok_or("--delay N")?;
            }
            "--direct" => direct = true,
            "--reclaim" => reclaim = true,
            "--ready" => {
                i += 1;
                ready.push(orchestrate::Condition::parse(a.get(i).ok_or("--ready <condition>")?)?);
            }
            x => return Err(format!("unknown option {x}")),
        }
        i += 1;
    }
    let scan = scan_now(false);
    let e = scan.entries.iter().find(|e| e.id == id).ok_or_else(|| format!("no entry {id}"))?;
    // Everything is decided before the Windows entry is touched.
    let it = takeover::take(e, group, delay, &|x| {
        if direct && x.target.kind == orchestrate::TargetKind::Shortcut {
            let li = inventory::read_shortcut(&x.target.path).ok_or("--direct: cannot read the shortcut")?;
            if !li.target.to_lowercase().ends_with(".exe") || !std::path::Path::new(&li.target).is_file() {
                return Err(format!("--direct: shortcut target is not an existing .exe: {}", li.target));
            }
            x.target = orchestrate::Target { kind: orchestrate::TargetKind::Exe, path: li.target, args: li.args, work_dir: li.work_dir, ps_bypass: false, use_pwsh: false };
        }
        x.ready_when = ready.clone();
        x.auto_reclaim = reclaim;
        Ok(())
    })?;
    println!("taken over: {} -> {:?} {} {}", it.name, it.group, it.target.path, it.target.args);
    Ok(())
}

/// Manual start, base = now. Used by the CLI and by the tray menu.
pub fn launch_now(only: Option<Vec<String>>, run_id: Option<String>) -> Result<orchestrate::RunSummary, String> {
    if elevate::raised() {
        return Err(tray::raised_text().into());
    }
    let m = orchestrate::ManagedConfig::try_load()?;
    let ids: Option<Vec<String>> = match only {
        None => None,
        Some(o) => Some(o.iter().map(|k| m.resolve(k).map(|i| i.id.clone()).ok_or_else(|| format!("no managed item '{k}'"))).collect::<Result<_, _>>()?),
    };
    let mut c = orchestrate::Coordinator::new(m, Arc::new(orchestrate::SilentLauncher), Arc::new(orchestrate::NetChecker), chrono::Local::now(), "manual", "launch-managed");
    if let Some(id) = run_id {
        c.summary.lock().unwrap().run_id = id;
        // The window follows this run while it goes on.
        let sm = Arc::clone(&c.summary);
        c.on_event = Some(Arc::new(move |_| orchestrate::save_progress(&sm)));
    }
    let s = Arc::new(c).run(ids.as_deref());
    orchestrate::persist(&s);
    for e in &s.events {
        println!("+{:>6.2}s  {:<24} {:<18} {}", e.offset, e.item_name, e.state.label(), e.detail);
    }
    Ok(s)
}
