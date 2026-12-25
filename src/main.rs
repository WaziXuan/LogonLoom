#![windows_subsystem = "windows"]
//! LogonLoom

pub mod apps;
pub mod changes;
pub mod core;
pub mod elevate;
pub mod icon;
pub mod inventory;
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
  logonloom --check         只读检查：程序是否在运行、是否就绪、登录任务（不启动任何东西） / read-only health check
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
            cli_check()
        }
        "--auto-update" => {
            core::attach_console();
            report(match args.get(1).map(String::as_str) {
                Some(v @ ("on" | "off")) => AppConfig::update(|c| c.auto_update = v == "on").map(|_| ()),
                _ => Err("--auto-update on|off".into()),
            })
        }
        "--sleep" => {
            // Harmless long-running stand-in used by the self-test.
            std::thread::sleep(std::time::Duration::from_secs(args.get(1).and_then(|s| s.parse().ok()).unwrap_or(5)));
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
fn cli_check() -> i32 {
    use orchestrate::{Checker, Launcher};
    let mut bad = false;
    match orchestrate::ManagedConfig::try_load() {
        Err(e) => {
            println!("config: {e}");
            bad = true;
        }
        Ok(m) => {
            for it in &m.items {
                let known = !it.running_match.trim().is_empty() || it.target.kind == orchestrate::TargetKind::Task || orchestrate::resolve_exe(&it.target).is_some_and(|x| !core::procs::is_generic_host(&x));
                let run = match orchestrate::SilentLauncher.find_running(it) {
                    Ok(Some((pid, path))) => format!("running pid {pid}  {path}"),
                    Ok(None) if !known => "cannot be recognised (a script; add a match rule)".into(),
                    Ok(None) => {
                        // A task may simply have finished.
                        bad |= it.enabled && it.target.kind != orchestrate::TargetKind::Task;
                        "not running".into()
                    }
                    Err(e) => {
                        bad |= it.enabled;
                        format!("unknown: {e}")
                    }
                };
                let win = match it.origin.as_ref().map(|o| changes::read_like(&o.original)) {
                    None => "custom item".into(),
                    Some(Ok(s)) if s.is_enabled() => {
                        bad |= it.enabled;
                        "Windows entry ON (would start twice)".into()
                    }
                    Some(Ok(_)) => "Windows entry off".to_string(),
                    Some(Err(e)) => {
                        bad = true;
                        format!("Windows entry unreadable: {e}")
                    }
                };
                bad |= it.pending;
                println!("{}  enabled={} pending={}  {run}  |  {win}", it.name, it.enabled, it.pending);
                for c in &it.ready_when {
                    let (ok, d) = orchestrate::NetChecker.check(c, std::time::Duration::from_secs(8));
                    bad |= !ok && it.enabled;
                    println!("  {} {c}  {d}", if ok { "ok  " } else { "FAIL" });
                }
            }
        }
    }
    // Only told: a script that failed says nothing about the startup plan.
    let notes = scripts::Notes::load();
    for s in scripts::Config::load().scripts {
        let r = scripts::look(&s, &notes);
        println!("script {}  {:?}  {}", s.name, r.state, r.detail.replace('\n', " "));
    }
    match takeover::self_task_problem() {
        None => println!("logon task: ok"),
        Some(p) => {
            println!("logon task: {p}");
            bad = true;
        }
    }
    if bad { 2 } else { 0 }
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
