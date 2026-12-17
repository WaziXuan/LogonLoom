//! Take an autostart entry under LogonLoom (original entry kept, only switched off) and hand it back.
//! Plus LogonLoom's own logon task.
//!
//! Both directions are two-phase so a crash can never leave "both start it" or "nobody starts it":
//! the item is first saved as `pending` (never launched), then the Windows entry is switched,
//! then the item is finalised. `recover()` (run at tray start) settles leftovers by looking at the
//! Windows entry: off → the item is ours, on → the item goes away.

use std::time::Duration;

use crate::changes::{self, Action, Switch, Verdict};
use crate::core::{self, paths, t};
use crate::inventory::{entry_exists, NativeState, SourceKind, StartupEntry};
use crate::orchestrate::{launch_lock, resolve_exe, Group, ManagedConfig, ManagedItem, Origin, Target, TargetKind};
use crate::tasks;
use crate::tf;

pub const SELF_TASK: &str = r"\LogonLoom";

fn kind_for(path: &str) -> TargetKind {
    match std::path::Path::new(path).extension().map(|e| e.to_string_lossy().to_lowercase()).as_deref() {
        Some("ps1" | "cmd" | "bat" | "vbs" | "js") => TargetKind::Script,
        Some("lnk") => TargetKind::Shortcut,
        _ => TargetKind::Exe,
    }
}

pub fn op_lock() -> Result<core::NamedLock, String> {
    core::NamedLock::acquire("Takeover", Duration::from_secs(30))
}

/// `customize` sets the final shape of the item (target, conditions, reclaim...) before anything changes.
pub fn take(e: &StartupEntry, group: Group, delay: u32, customize: &dyn Fn(&mut ManagedItem) -> Result<(), String>) -> Result<ManagedItem, String> {
    take_inner(e, group, delay, customize, true)
}

/// `require_self_task` is false only in self-tests.
pub fn take_inner(e: &StartupEntry, group: Group, delay: u32, customize: &dyn Fn(&mut ManagedItem) -> Result<(), String>, require_self_task: bool) -> Result<ManagedItem, String> {
    if !e.can_take_over {
        return Err(if e.toggle_block.is_empty() { t("这个入口暂不支持接管", "this entry cannot be taken over yet").into() } else { e.toggle_block.clone() });
    }
    // Held from the logon-task check to the end, so the task cannot be removed in between.
    let _op = op_lock()?;
    if require_self_task && (self_task_problem().is_some() || !self_task_installed()) {
        return Err(t("请先在「设置」里打开「登录时启动 LogonLoom」，否则接管后这个程序下次开机就不会启动了。", "Turn on 'Start LogonLoom at logon' first, otherwise the program would no longer start.").into());
    }
    let target = if e.kind == SourceKind::StartupFolder && e.location.to_lowercase().ends_with(".lnk") {
        Target { kind: TargetKind::Shortcut, path: e.location.clone(), args: String::new(), work_dir: String::new(), ps_bypass: false, use_pwsh: false }
    } else {
        let exe = e.exe.clone().ok_or(t("找不到程序路径", "no program path"))?;
        Target { kind: kind_for(&exe), path: exe, args: e.args.clone(), work_dir: e.work_dir.clone(), ps_bypass: false, use_pwsh: false }
    };
    let before = changes::capture(e)?;
    let was_on = before.is_enabled() && e.state != NativeState::Disabled;
    let mut item = ManagedItem::new(&e.name, target);
    item.group = group;
    item.delay_seconds = delay;
    // An entry that was off stays off.
    item.enabled = was_on;
    item.pending = true;
    item.origin = Some(Origin {
        entry_id: e.id.clone(), source: e.source_label.clone(), location: e.location.clone(), value_name: e.value_name.clone(),
        take_over_op: String::new(), original: before.clone(), disabled: before.clone(),
    });
    customize(&mut item)?;
    if item.target.path.trim().is_empty() {
        return Err(t("目标程序路径为空", "empty target path").into());
    }
    // Only take what we will really be able to start: after this, Windows no longer does.
    if item.target.kind == TargetKind::Shortcut && item.running_match.trim().is_empty() && resolve_exe(&item.target).is_none() {
        return Err(t("这个快捷方式指向的不是 .exe，无法判断它是否已在运行，没有接管。", "This shortcut does not point to an .exe, so a running copy cannot be recognised; not taken over.").into());
    }
    if let Some(x) = resolve_exe(&item.target) {
        if !std::path::Path::new(&x).is_file() {
            return Err(tf!("程序文件不存在：{}", "program file is missing: {}", x));
        }
    }
    // Phase 1: saved but pending (never launched).
    ManagedConfig::update(|cfg| {
        if cfg.items.iter().any(|i| i.origin.as_ref().map(|o| o.entry_id == e.id).unwrap_or(false)) {
            return Err(t("已经接管过了", "already managed").into());
        }
        item.order = cfg.items.iter().filter(|i| i.group == group).count() as i32;
        cfg.items.push(item.clone());
        Ok(())
    })?;
    // Phase 2: switch the Windows entry off (journaled).
    let res = if was_on {
        changes::set_enabled(e, false, Action::TakeOver, Some(&item.id), t("接管到 LogonLoom", "taken over by LogonLoom")).map(|r| (r.op_id, r.after))
    } else {
        Ok((String::new(), before.clone()))
    };
    // Phase 3: finalise, or roll back.
    match res {
        Ok((op, after)) => {
            let (_, out) = ManagedConfig::update(|cfg| {
                let it = cfg.items.iter_mut().find(|i| i.id == item.id).ok_or(t("接管中的项目不见了", "item vanished during take-over"))?;
                let o = it.origin.as_mut().unwrap();
                o.take_over_op = op.clone();
                o.disabled = after.clone();
                it.pending = false;
                Ok(it.clone())
            })?;
            Ok(out)
        }
        Err(err) => {
            // Forget the item only when Windows certainly still starts the program.
            // Otherwise it stays pending and `recover` settles it.
            if changes::read_like(&before).is_ok_and(|s| s.is_enabled()) {
                let _ = ManagedConfig::update(|cfg| {
                    cfg.items.retain(|i| i.id != item.id);
                    Ok(())
                });
            }
            Err(err)
        }
    }
}

/// Give the entry back to Windows exactly as it was before take-over, then remove the item.
/// Refuses while other items depend on it (removing that dependency silently could start them too early).
pub fn release(item_id: &str) -> Result<String, String> {
    let _op = op_lock()?;
    let cfg = ManagedConfig::try_load()?;
    let item = cfg.items.iter().find(|i| i.id == item_id).cloned().ok_or(t("找不到这一项", "item not found"))?;
    let dependents: Vec<String> = cfg.items.iter().filter(|o| o.id != item.id && o.depends_on.iter().any(|d| d == &item.id || d.eq_ignore_ascii_case(&item.name))).map(|o| o.name.clone()).collect();
    if !dependents.is_empty() {
        return Err(tf!("「{}」还依赖它，先在它们的编辑里去掉这个依赖再释放。", "{} still depend on it; remove that dependency first.", dependents.join("、")));
    }
    let Some(o) = item.origin.clone() else {
        ManagedConfig::update(|cfg| {
            cfg.items.retain(|i| i.id != item.id);
            Ok(())
        })?;
        return Ok(t("自定义项目已删除。", "Custom item removed.").into());
    };
    // No run may be about to launch it while it changes hands.
    let _launch = launch_lock(&item, Duration::from_secs(20))?;
    let now: Switch = changes::read_like(&o.original)?;
    let verdict = changes::judge_release(&o.original, &o.disabled, &now);
    if verdict == Verdict::Conflict {
        return Err(tf!("原入口在接管后被别的程序改过（现在 {}），为避免覆盖没有释放。", "The original entry was changed after take-over (now {}); not released.", now.describe()));
    }
    // The entry itself may be gone (program updated or reinstalled). Then its switch means nothing and
    // Windows would not start the program: keep the item, as a custom one that can simply be removed.
    if o.original.is_enabled() && entry_exists(&o.entry_id, &o.location, &o.value_name) == Some(false) {
        ManagedConfig::update(|cfg| {
            let i = cfg.items.iter_mut().find(|i| i.id == item.id).ok_or(t("找不到这一项", "item not found"))?;
            i.origin = None;
            i.auto_reclaim = false;
            Ok(())
        })?;
        return Err(t("Windows 里原来的自启项已经不在了，没法交还。它改成了自定义项目，仍由 LogonLoom 启动；不想要的话再点「删除」。", "The original Windows entry no longer exists, so there is nothing to hand back to. It is now a custom item, still started by LogonLoom; Remove it if you do not want it.").into());
    }
    // Phase 1: pending — no run will launch it from now on.
    ManagedConfig::update(|cfg| {
        // Again under the config lock: the editor may have added one meanwhile (it refuses pending items).
        if cfg.items.iter().any(|x| x.id != item.id && x.depends_on.iter().any(|d| d == &item.id || d.eq_ignore_ascii_case(&item.name))) {
            return Err(t("刚有别的项目依赖了它，没有释放", "another item just came to depend on it; not released").into());
        }
        let i = cfg.items.iter_mut().find(|i| i.id == item.id).ok_or(t("找不到这一项", "item not found"))?;
        i.pending = true;
        i.releasing = true;
        Ok(())
    })?;
    // Phase 2: restore the Windows entry.
    let msg = match verdict {
        Verdict::AlreadyRestored => Ok(t("原入口已经是接管前的状态。", "Original entry already restored.").to_string()),
        _ => changes::write(&o.entry_id, &item.name, &o.source, Action::Release, now, o.original.clone(), Some(&item.id), None, t("从 LogonLoom 释放", "released from LogonLoom"))
            .map(|_| t("已交还给 Windows（恢复到接管前的状态）。", "Handed back to Windows (restored to the pre-take-over state).").to_string()),
    };
    // Phase 3: remove, or un-pend on failure.
    match msg {
        Ok(m) => {
            ManagedConfig::update(|cfg| {
                cfg.items.retain(|i| i.id != item.id);
                Ok(())
            })?;
            Ok(m)
        }
        Err(e) => {
            // Ours again only when the Windows entry is certainly off; otherwise `recover` settles it.
            if changes::read_like(&o.original).is_ok_and(|s| !s.is_enabled()) {
                let _ = ManagedConfig::update(|cfg| {
                    if let Some(i) = cfg.items.iter_mut().find(|i| i.id == item.id) {
                        i.pending = false;
                        i.releasing = false;
                    }
                    Ok(())
                });
            }
            Err(e)
        }
    }
}

/// Settle half-finished take-overs / releases after a crash. The Windows entry decides:
/// back on → the item is removed; still off → the item is (still) ours, except when it was being
/// released and the entry had been off from the start: then the release is simply finished.
pub fn recover() -> Vec<String> {
    let Ok(_op) = op_lock() else { return vec![] };
    let Ok(cfg) = ManagedConfig::try_load() else { return vec![] };
    if !cfg.items.iter().any(|i| i.pending) {
        return vec![];
    }
    let mut notes = vec![];
    let r = ManagedConfig::update(|cfg| {
        let mut keep = vec![];
        for mut it in std::mem::take(&mut cfg.items) {
            if !it.pending {
                keep.push(it);
                continue;
            }
            // Read once; judge and store the same value.
            let now = it.origin.as_ref().map(|o| changes::read_like(&o.original));
            let was_on = it.origin.as_ref().is_some_and(|o| o.original.is_enabled());
            let gone = it.origin.as_ref().is_some_and(|o| entry_exists(&o.entry_id, &o.location, &o.value_name) == Some(false));
            match now {
                Some(Ok(_)) if gone && was_on => {
                    notes.push(tf!("「{}」：Windows 里原来的自启项已经不在了，改为自定义项目，仍由 LogonLoom 启动", "'{}': its Windows entry no longer exists; kept as a custom item", it.name));
                    it.origin = None;
                    it.auto_reclaim = false;
                    it.pending = false;
                    it.releasing = false;
                    keep.push(it);
                }
                Some(Ok(s)) if it.releasing && !s.is_enabled() && !was_on => {
                    notes.push(tf!("「{}」：释放已完成（原入口本来就是关的）", "'{}': release completed (the entry was off from the start)", it.name));
                }
                Some(Ok(s)) if !s.is_enabled() => {
                    if it.releasing {
                        notes.push(tf!("「{}」：上次释放没有完成，仍由 LogonLoom 启动", "'{}': the release did not complete; LogonLoom keeps starting it", it.name));
                        it.pending = false;
                        it.releasing = false;
                        keep.push(it);
                        continue;
                    }
                    if let Some(o) = it.origin.as_mut() {
                        o.disabled = s;
                    }
                    it.pending = false;
                    notes.push(tf!("「{}」：接管已完成（程序意外中断后补完）", "'{}': take-over completed after an interruption", it.name));
                    keep.push(it);
                }
                Some(Ok(_)) | None => {
                    notes.push(tf!("「{}」：Windows 自启是开的，已从编排移除（程序意外中断后补完）", "'{}': the Windows entry is on, removed from orchestration", it.name));
                }
                Some(Err(e)) => {
                    // Cannot tell: keep it pending (never launched) and say so.
                    notes.push(tf!("「{}」：接管/释放没完成，读不到原入口：{}", "'{}': unfinished take-over/release, cannot read the entry: {}", it.name, e));
                    keep.push(it);
                }
            }
        }
        cfg.items = keep;
        Ok(())
    });
    if let Err(e) = r {
        notes.push(e);
    }
    for n in &notes {
        core::log(n);
    }
    notes
}

// ---------------------------------------------------------------- own logon task

fn exe_matches(p: &str) -> bool {
    let a = core::expand_env(p.trim_matches('"')).to_lowercase();
    a == paths::exe().to_string_lossy().to_lowercase()
}

pub fn self_task_installed() -> bool {
    tasks::find(SELF_TASK).map(|t| t.enabled && t.exec_actions.iter().any(|a| exe_matches(&a.path))).unwrap_or(false)
}

/// Everything that would stop the logon task from starting the managed programs.
pub fn self_task_problem() -> Option<String> {
    let managed = ManagedConfig::load().items.iter().any(|i| i.enabled);
    let Some(ti) = tasks::find(SELF_TASK) else {
        return managed.then(|| t("LogonLoom 的登录任务不见了：交给它的程序下次登录不会启动", "LogonLoom's logon task is missing: managed programs will not start at next logon").into());
    };
    if !ti.enabled {
        return Some(t("LogonLoom 的登录任务被停用了", "LogonLoom's logon task is disabled").into());
    }
    let Some(a) = ti.exec_actions.iter().find(|a| exe_matches(&a.path)) else {
        return Some(tf!("LogonLoom 的登录任务指向别的位置：{}", "LogonLoom's logon task points elsewhere: {}", ti.exec_actions.iter().map(|a| a.path.clone()).collect::<Vec<_>>().join(", ")));
    };
    // Exactly how `main` reads it: first argument, case-sensitive.
    if a.args.split_whitespace().next() != Some("--autostart") {
        return Some(tf!("LogonLoom 的登录任务参数不对（{}），应为 --autostart", "LogonLoom's logon task has wrong arguments ({}); expected --autostart", a.args));
    }
    if !ti.triggers.iter().any(|tr| tr.0 == tasks::TRIGGER_LOGON && tr.1) {
        return Some(t("LogonLoom 的登录任务没有启用的「登录时」触发器", "LogonLoom's logon task has no enabled logon trigger").into());
    }
    None
}

pub fn install_self_task() -> Result<(), String> {
    let exe = paths::exe().to_string_lossy().to_string();
    let user = core::session::user_name();
    tasks::register_logon_task(&tasks::SelfTaskSpec {
        name: "LogonLoom",
        exe: &exe,
        args: "--autostart",
        user: &user,
        description: "LogonLoom: starts managed programs right after sign-in.",
    })
    .map_err(|e| e.to_string())?;
    core::log(format!("self task installed -> {exe}"));
    match self_task_problem() {
        None => Ok(()),
        Some(p) => Err(tf!("登录任务建好了，但读回来不对：{}", "logon task created but reads back wrong: {}", p)),
    }
}

/// Refuses while programs are handed to LogonLoom (they would silently stop starting), unless `force`.
pub fn uninstall_self_task(force: bool) -> Result<(), String> {
    let _op = op_lock()?;
    if !force {
        let names: Vec<String> = ManagedConfig::try_load()?.items.iter().filter(|i| i.origin.is_some()).map(|i| i.name.clone()).collect();
        if !names.is_empty() {
            return Err(tf!("还有程序交给了 LogonLoom（{}）。先在「启动编排」里释放它们，否则删掉登录任务后它们开机就不启动了。", "Programs are still managed ({}). Release them first, or they will stop starting at logon.", names.join("、")));
        }
    }
    match tasks::delete_task(SELF_TASK) {
        Ok(()) => Ok(()),
        Err(e) if e.code().0 as u32 == 0x80070002 => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}
