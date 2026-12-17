#![windows_subsystem = "windows"]
//! LogonLoom — see docs/DESIGN.md.

pub mod changes;
pub mod core;
pub mod inventory;
pub mod orchestrate;
pub mod selftest;
pub mod takeover;
pub mod tasks;
pub mod tray;
pub mod ui;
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
  logonloom --ui            只打开管理窗口 / open the window only
  logonloom --scan [--json] [--verify]  列出所有自启项 / list autostart entries
  logonloom --install-task | --uninstall-task
  logonloom --selftest      自检（只在临时目录和测试项上操作） / self-test"
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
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
            report(takeover::uninstall_self_task())
        }
        "--launch-managed" => {
            core::attach_console();
            let only: Vec<String> = args[1..].to_vec();
            launch_now(if only.is_empty() { None } else { Some(only) });
            0
        }
        "--take" => {
            core::attach_console();
            report(cli_take(&args[1..]))
        }
        "--ui" => {
            ui::run();
            0
        }
        "--help" | "-h" | "/?" => {
            core::attach_console();
            println!("{}", usage().replace("{ver}", VERSION));
            0
        }
        _ => tray::run(first == "--autostart"),
    };
    std::process::exit(code);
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
    let mut m = orchestrate::ManagedConfig::load();
    let it = takeover::take(e, &mut m, group, delay)?;
    let mut m = orchestrate::ManagedConfig::load();
    let x = m.items.iter_mut().find(|x| x.id == it.id).ok_or("item vanished")?;
    if direct && x.target.kind == orchestrate::TargetKind::Shortcut {
        if let Some(li) = inventory::read_shortcut(&x.target.path) {
            x.target = orchestrate::Target { kind: orchestrate::TargetKind::Exe, path: li.target, args: li.args, work_dir: li.work_dir, ps_bypass: false, use_pwsh: false };
        }
    }
    x.ready_when = ready;
    x.auto_reclaim = reclaim;
    println!("taken over: {} -> {:?} {} {}", x.name, x.group, x.target.path, x.target.args);
    m.save()
}

/// Manual start, base = now. Used by the CLI and by the tray menu.
pub fn launch_now(only: Option<Vec<String>>) -> orchestrate::RunSummary {
    let m = orchestrate::ManagedConfig::load();
    let ids: Option<Vec<String>> = only.map(|o| o.iter().filter_map(|k| m.resolve(k).map(|i| i.id.clone())).collect());
    let c = Arc::new(orchestrate::Coordinator::new(m, Arc::new(orchestrate::SilentLauncher), Arc::new(orchestrate::NetChecker), chrono::Local::now(), "manual", "launch-managed"));
    let s = c.run(ids.as_deref());
    orchestrate::persist(&s);
    for e in &s.events {
        println!("+{:>6.2}s  {:<24} {:<18} {}", e.offset, e.item_name, e.state.label(), e.detail);
    }
    s
}
