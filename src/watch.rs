//! New-entry detection against a baseline, auto-reclaim, and change notifications.

use std::collections::{BTreeMap, HashMap};
use std::sync::mpsc::Sender;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

use crate::changes::{self, Action};
use crate::core::{self, paths, split_command, t};
use crate::inventory::{NativeState, ScanResult, SourceKind, StartupEntry, Tier};
use crate::orchestrate::{ManagedConfig, TargetKind};
use crate::tf;

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Baseline {
    pub schema_version: u32,
    pub created_at: Option<DateTime<Local>>,
    pub entries: BTreeMap<String, String>,
    pub names: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
pub struct Finding {
    pub kind: &'static str,
    pub entry_id: String,
    pub text: String,
}

pub fn compare(scan: &ScanResult, update: bool) -> Vec<Finding> {
    let mut b: Baseline = core::load_json(&paths::baseline());
    // Tasks that could not be read this time are still known, or all of them would be news the next time.
    let unread = !scan.errors.is_empty();
    let first = b.created_at.is_none();
    let mut out = vec![];
    if !first {
        for e in &scan.entries {
            if e.tier == Tier::Windows && e.kind == SourceKind::Service {
                continue;
            }
            match b.entries.get(&e.id) {
                None => out.push(Finding { kind: "new", entry_id: e.id.clone(), text: tf!("“{}”已设置为登录时启动（{}）", "“{}” is set to start at sign-in ({})", e.name, e.source_label) }),
                Some(fp) if *fp != e.fingerprint => out.push(Finding { kind: "changed", entry_id: e.id.clone(), text: tf!("“{}”的启动命令已更改", "The startup command of “{}” changed", e.name) }),
                _ => {}
            }
        }
    }
    for e in scan.entries.iter().filter(|e| e.managed && e.kind != SourceKind::Task && e.state == NativeState::Enabled) {
        out.push(Finding { kind: "reenabled", entry_id: e.id.clone(), text: tf!("“{}”由启动计划管理，但其 Windows 启动项已重新启用。", "“{}” is managed by the startup plan, but its Windows startup entry is on again.", e.name) });
    }
    if update || first {
        b.schema_version = 1;
        b.created_at.get_or_insert_with(Local::now);
        b.entries.retain(|id, _| unread && id.starts_with("task:"));
        b.names.retain(|id, _| unread && id.starts_with("task:"));
        b.entries.extend(scan.entries.iter().map(|e| (e.id.clone(), e.fingerprint.clone())));
        b.names.extend(scan.entries.iter().map(|e| (e.id.clone(), e.name.clone())));
        let _ = core::save_json(&paths::baseline(), &b);
    }
    out
}

static RECENT: Mutex<Option<HashMap<String, Vec<Instant>>>> = Mutex::new(None);

/// Switch the Windows entry off again for managed items that opted in, max 3 times a minute.
pub fn reclaim(scan: &ScanResult, cfg: &mut ManagedConfig) -> Vec<String> {
    let mut notes = vec![];
    let mut dirty = false;
    let ids: Vec<String> = cfg.items.iter().filter(|i| i.auto_reclaim && i.enabled && i.origin.is_some() && !i.pending).map(|i| i.id.clone()).collect();
    let mut paused: Vec<String> = vec![];
    for id in ids {
        let it = cfg.items.iter().find(|i| i.id == id).unwrap().clone();
        let o = it.origin.as_ref().unwrap();
        let Some(e) = scan.entries.iter().find(|x| x.id == o.entry_id) else { continue };
        // Nothing in the background asks for administrator rights.
        if e.state != NativeState::Enabled || !e.can_toggle || e.needs_admin {
            continue;
        }
        // Only what was taken over: a command that changed since is the user's to look at.
        if !o.command.is_empty() && o.command != e.raw_command {
            continue;
        }
        if it.target.kind == TargetKind::Exe {
            let p = split_command(&e.raw_command, &core::file_exists);
            if p.exe.map(|x| x.to_lowercase()) != Some(core::expand_env(&it.target.path).to_lowercase()) {
                continue;
            }
        }
        // The scan may be old: under the take-over lock, check that it is still ours to switch off.
        // (A paused or released item must keep its Windows entry, or nobody would start it.)
        let Ok(_op) = crate::takeover::op_lock() else { continue };
        let ours = ManagedConfig::try_load().is_ok_and(|c| c.items.iter().any(|i| i.id == id && i.auto_reclaim && i.enabled && !i.pending));
        if !ours || crate::inventory::command_changed(e) || !changes::capture(e).is_ok_and(|s| s.is_enabled()) {
            continue;
        }
        let mut g = RECENT.lock().unwrap();
        let list = g.get_or_insert_with(HashMap::new).entry(id.clone()).or_default();
        list.retain(|t| t.elapsed() < Duration::from_secs(60));
        if list.len() >= 3 {
            notes.push(tf!("“{}”多次重新启用其启动项，已停止自动禁用。", "“{}” keeps turning its startup entry back on. Automatic disabling has stopped.", it.name));
            paused.push(id.clone());
            if let Some(m) = cfg.items.iter_mut().find(|i| i.id == id) {
                m.auto_reclaim = false;
            }
            dirty = true;
            continue;
        }
        match changes::set_enabled(e, false, Action::AutoReclaim, Some(&id), t("自动禁用", "Auto-disable")) {
            Ok(_) => {
                list.push(Instant::now());
                notes.push(tf!("已自动禁用“{}”的 Windows 启动项。", "The Windows startup entry for “{}” was disabled automatically.", it.name));
            }
            Err(err) => notes.push(format!("{}: {err}", it.name)),
        }
    }
    if dirty {
        let _ = ManagedConfig::update(|c| {
            for i in c.items.iter_mut().filter(|i| paused.contains(&i.id)) {
                i.auto_reclaim = false;
            }
            Ok(())
        });
    }
    notes
}

/// Watches Run keys, StartupApproved and the startup folders; sends () (debounced by the receiver).
pub fn start_watchers(tx: Sender<()>) {
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Registry::*;
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
    let keys: [(HKEY, &str, bool, REG_SAM_FLAGS); 4] = [
        (HKEY_CURRENT_USER, r"Software\Microsoft\Windows\CurrentVersion\Run", false, KEY_WOW64_64KEY),
        (HKEY_CURRENT_USER, r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved", true, KEY_WOW64_64KEY),
        (HKEY_LOCAL_MACHINE, r"Software\Microsoft\Windows\CurrentVersion\Run", false, KEY_WOW64_64KEY),
        (HKEY_LOCAL_MACHINE, r"Software\Microsoft\Windows\CurrentVersion\Run", false, KEY_WOW64_32KEY),
    ];
    for (root, path, subtree, view) in keys {
        let tx = tx.clone();
        let root_raw = root.0 as usize;
        std::thread::Builder::new().name(format!("watch {path}")).spawn(move || unsafe {
            let root = HKEY(root_raw as _);
            let mut k = HKEY::default();
            let w = core::wide(path);
            if RegOpenKeyExW(root, windows::core::PCWSTR(w.as_ptr()), Some(0), KEY_NOTIFY | view, &mut k).is_err() {
                return;
            }
            let Ok(ev) = CreateEventW(None, false, false, None) else { return };
            loop {
                if RegNotifyChangeKeyValue(k, subtree, REG_NOTIFY_CHANGE_NAME | REG_NOTIFY_CHANGE_LAST_SET, Some(ev), true).is_err() {
                    break;
                }
                if WaitForSingleObject(ev, INFINITE) != WAIT_OBJECT_0 {
                    break;
                }
                if tx.send(()).is_err() {
                    break;
                }
            }
            let _ = CloseHandle(ev);
            let _ = RegCloseKey(k);
        }).ok();
    }
    // Startup folders: poll their listing (cheap; avoids another dependency).
    std::thread::Builder::new().name("watch folders".into()).spawn(move || {
        let dirs: Vec<std::path::PathBuf> = [
            std::env::var_os("APPDATA").map(|a| std::path::PathBuf::from(a).join(r"Microsoft\Windows\Start Menu\Programs\Startup")),
            std::env::var_os("ProgramData").map(|a| std::path::PathBuf::from(a).join(r"Microsoft\Windows\Start Menu\Programs\StartUp")),
        ].into_iter().flatten().collect();
        let snap = |dirs: &[std::path::PathBuf]| -> Vec<(String, u64)> {
            let mut v = vec![];
            for d in dirs {
                if let Ok(rd) = std::fs::read_dir(d) {
                    for f in rd.filter_map(Result::ok) {
                        let m = f.metadata().ok().and_then(|m| m.modified().ok()).and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
                        v.push((f.path().to_string_lossy().to_string(), m));
                    }
                }
            }
            v.sort();
            v
        };
        let mut last = snap(&dirs);
        loop {
            std::thread::sleep(Duration::from_secs(10));
            let now = snap(&dirs);
            if now != last {
                last = now;
                if tx.send(()).is_err() {
                    break;
                }
            }
        }
    }).ok();
}

/// Entries the user should look at, for the tray tooltip / notification.
pub fn problems(scan: &ScanResult) -> Vec<&StartupEntry> {
    scan.entries.iter().filter(|e| e.tier != Tier::Windows && e.health >= crate::inventory::Health::Warning).collect()
}
