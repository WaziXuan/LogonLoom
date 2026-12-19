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
use crate::inventory::{command_changed, entry_exists, NativeState, SourceKind, StartupEntry};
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

/// Windows opens any file in a Startup folder; LogonLoom starts programs and scripts only.
pub fn startable(path: &str) -> bool {
    kind_for(path) != TargetKind::Exe || std::path::Path::new(path).extension().is_none_or(|e| ["exe", "com", "scr"].iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// The Windows entry is gone, so there is nothing to hand back to: LogonLoom goes on starting the app.
fn make_custom(i: &mut ManagedItem) {
    if let Some((from, d)) = i.origin.take().and_then(|o| o.direct.map(|d| (o.location, d))) {
        // The shortcut went with its entry. (Not another one that the user has chosen since.)
        if i.target.kind == TargetKind::Shortcut && i.target.path.eq_ignore_ascii_case(&from) && !std::path::Path::new(&core::expand_env(&i.target.path)).is_file() {
            let edited = |mine: &str, was: String| if mine.trim().is_empty() { was } else { mine.to_string() };
            i.target = Target { args: edited(&i.target.args, d.args.clone()), work_dir: edited(&i.target.work_dir, d.work_dir.clone()), ..d };
        }
    }
    (i.auto_reclaim, i.pending, i.releasing) = (false, false, false);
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
        return Err([&e.take_block, &e.toggle_block].into_iter().find(|s| !s.is_empty()).cloned().unwrap_or_else(|| t("此项目不支持添加到启动计划。", "This item can't be added to the startup plan.").into()));
    }
    // Held from the logon-task check to the end, so the task cannot be removed in between.
    let _op = op_lock()?;
    if require_self_task && (self_task_problem().is_some() || !self_task_installed()) {
        return Err(t("请先在“设置”中打开“登录时启动 LogonLoom”，否则此应用不会在登录时启动。", "First turn on Start LogonLoom when I sign in in Settings. Otherwise this app won't start.").into());
    }
    // The window may have been open for a while: only what the user saw is taken over.
    let changed = || Err(t("此启动项刚刚被更改。请刷新后重试。", "This startup entry just changed. Refresh and try again.").to_string());
    if entry_exists(&e.id, &e.location, &e.value_name) == Some(false) || command_changed(e) {
        return changed();
    }
    // A scheduled task is left exactly as it is: switched off, nobody could run it, and only the task can
    // start the app with administrator rights without asking. The plan follows it and steps in if needed.
    if e.kind == SourceKind::Task {
        if let Some(why) = tasks::find(&e.location).map_or(Some(t("找不到此任务。", "Task not found.")), |ti| tasks::plan_block(&ti)) {
            return Err(why.into());
        }
        let mut item = ManagedItem::new(&e.name, Target { kind: TargetKind::Task, path: e.location.clone(), args: String::new(), work_dir: String::new(), ps_bypass: false, use_pwsh: false });
        (item.group, item.delay_seconds) = (group, delay);
        customize(&mut item)?;
        let (_, item) = ManagedConfig::update(|cfg| {
            if cfg.origin_ids().contains(&e.id) {
                return Err(t("此应用已在启动计划中。", "This app is already in the startup plan.").into());
            }
            item.order = cfg.next_order(item.group);
            item.name = cfg.free_name(&item.name);
            cfg.items.push(item.clone());
            Ok(item.clone())
        })?;
        return Ok(item);
    }
    let direct = |exe: &str| Target { kind: TargetKind::Exe, path: exe.into(), args: e.args.clone(), work_dir: e.work_dir.clone(), ps_bypass: false, use_pwsh: false };
    let target = if e.kind == SourceKind::StartupFolder && e.location.to_lowercase().ends_with(".lnk") {
        Target { kind: TargetKind::Shortcut, path: e.location.clone(), args: String::new(), work_dir: String::new(), ps_bypass: false, use_pwsh: false }
    } else {
        let exe = e.exe.clone().ok_or(t("找不到应用路径。", "App path not found."))?;
        if !startable(&exe) {
            return Err(t("此启动项不是应用或脚本，只能由 Windows 打开，因此不能添加。", "This entry isn't an app or a script. Only Windows can open it, so it can't be added.").into());
        }
        Target { kind: kind_for(&exe), ..direct(&exe) }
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
        take_over_op: String::new(), original: before.clone(), disabled: before.clone(), command: e.raw_command.clone(),
        direct: e.exe.as_deref().filter(|x| item.target.kind == TargetKind::Shortcut && x.to_lowercase().ends_with(".exe")).map(direct),
    });
    customize(&mut item)?;
    if item.target.path.trim().is_empty() {
        return Err(t("应用路径为空。", "The app path is empty.").into());
    }
    // Only take what we will really be able to start: after this, Windows no longer does.
    if item.target.kind == TargetKind::Shortcut && item.running_match.trim().is_empty() && resolve_exe(&item.target).is_none() {
        return Err(t("此快捷方式未指向 .exe 文件，无法确认应用是否正在运行，因此不能添加。", "This shortcut doesn't point to an .exe file, so it can't be added.").into());
    }
    if let Some(x) = resolve_exe(&item.target) {
        if !std::path::Path::new(&x).is_file() {
            return Err(tf!("找不到程序文件：{}", "Program file not found: {}", x));
        }
    }
    // Phase 1: saved but pending (never launched).
    ManagedConfig::update(|cfg| {
        if cfg.items.iter().any(|i| i.origin.as_ref().map(|o| o.entry_id == e.id).unwrap_or(false)) {
            return Err(t("此应用已在启动计划中。", "This app is already in the startup plan.").into());
        }
        item.order = cfg.next_order(item.group);
        item.name = cfg.free_name(&item.name);
        cfg.items.push(item.clone());
        Ok(())
    })?;
    // Phase 2: switch the Windows entry off (journaled).
    let res = if was_on {
        changes::set_enabled(e, false, Action::TakeOver, Some(&item.id), t("已添加到启动计划", "Added to the startup plan")).map(|r| (r.op_id, r.after))
    } else {
        Ok((String::new(), before.clone()))
    };
    // Phase 3: finalise, or roll back.
    match res {
        Ok((op, after)) => {
            let (_, out) = ManagedConfig::update(|cfg| {
                let it = cfg.items.iter_mut().find(|i| i.id == item.id).ok_or(t("处理过程中找不到此项目。", "The item disappeared while it was being added."))?;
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
            if err != crate::elevate::unfinished() && changes::read_like(&before).is_ok_and(|s| s.is_enabled()) {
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
    let item = cfg.items.iter().find(|i| i.id == item_id).cloned().ok_or(t("找不到此项目。", "Item not found."))?;
    let dependents: Vec<String> = cfg.items.iter().filter(|o| o.id != item.id && o.depends_on.iter().any(|d| d == &item.id || d.eq_ignore_ascii_case(&item.name))).map(|o| o.name.clone()).collect();
    if !dependents.is_empty() {
        return Err(tf!("“{}”依赖此应用。请先编辑并移除该依赖，然后还原。", "{} depends on this app. Remove that dependency first, then restore.", dependents.join("、")));
    }
    let Some(o) = item.origin.clone() else {
        ManagedConfig::update(|cfg| {
            needed(cfg, &item)?;
            cfg.items.retain(|i| i.id != item.id);
            Ok(())
        })?;
        return Ok(t("已删除自定义应用。", "Custom app deleted.").into());
    };
    // No run may be about to launch it while it changes hands.
    let _launch = launch_lock(&item, Duration::from_secs(20))?;
    let now: Switch = changes::read_like(&o.original)?;
    let verdict = changes::judge_release(&o.original, &o.disabled, &now);
    if verdict == Verdict::Conflict {
        return Err(tf!("原有的启动项已被其他应用更改（当前为 {}）。为避免覆盖，未执行还原。", "Another app changed the original entry (now {}), so it wasn't restored.", now.describe()));
    }
    // The entry itself may be gone (program updated or reinstalled). Then its switch means nothing and
    // Windows would not start the program: keep the item, as a custom one that can simply be removed.
    if o.original.is_enabled() && entry_exists(&o.entry_id, &o.location, &o.value_name) == Some(false) {
        ManagedConfig::update(|cfg| {
            make_custom(cfg.items.iter_mut().find(|i| i.id == item.id).ok_or(t("找不到此项目。", "Item not found."))?);
            Ok(())
        })?;
        return Err(t("找不到原有的 Windows 启动项，无法还原。此应用已改为自定义应用，仍由 LogonLoom 启动。如果不再需要，可将其删除。", "The original Windows startup entry no longer exists and can't be restored. The app is now a custom app that LogonLoom still starts. Delete it if you don't need it.").into());
    }
    // Phase 1: pending — no run will launch it from now on.
    ManagedConfig::update(|cfg| {
        // Again under the config lock: the editor may have added one meanwhile (it refuses pending items).
        needed(cfg, &item)?;
        let i = cfg.items.iter_mut().find(|i| i.id == item.id).ok_or(t("找不到此项目。", "Item not found."))?;
        i.pending = true;
        i.releasing = true;
        Ok(())
    })?;
    // Phase 2: restore the Windows entry.
    let msg = match verdict {
        Verdict::AlreadyRestored => Ok(t("原有的 Windows 启动项已是最初状态。", "The original Windows startup entry is already restored.").to_string()),
        _ => changes::write(&o.entry_id, &item.name, &o.source, Action::Release, now, o.original.clone(), Some(&item.id), None, t("从启动计划还原", "Restored from the startup plan"))
            .map(|_| t("已还原。此应用恢复为由 Windows 启动。", "Restored. Windows starts this app again.").to_string()),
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
            if e != crate::elevate::unfinished() && changes::read_like(&o.original).is_ok_and(|s| !s.is_enabled()) {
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

/// Does another item wait for this one?
fn needed(cfg: &ManagedConfig, item: &ManagedItem) -> Result<(), String> {
    if cfg.items.iter().any(|x| x.id != item.id && x.depends_on.iter().any(|d| d == &item.id || d.eq_ignore_ascii_case(&item.name))) {
        return Err(t("有其他应用依赖此应用，无法移除。", "Another app depends on this one, so it can't be removed.").into());
    }
    Ok(())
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
            if !it.pending || changes::in_flight(&it.id) {
                keep.push(it);
                continue;
            }
            // Read once; judge and store the same value.
            let now = it.origin.as_ref().map(|o| changes::read_like(&o.original));
            let was_on = it.origin.as_ref().is_some_and(|o| o.original.is_enabled());
            let gone = it.origin.as_ref().is_some_and(|o| entry_exists(&o.entry_id, &o.location, &o.value_name) == Some(false));
            match now {
                Some(Ok(_)) if gone && was_on => {
                    notes.push(tf!("“{}”：找不到原有的 Windows 启动项，已改为自定义应用。", "“{}”: The original Windows startup entry no longer exists. It is now a custom app.", it.name));
                    make_custom(&mut it);
                    keep.push(it);
                }
                Some(Ok(s)) if it.releasing && !s.is_enabled() && !was_on => {
                    notes.push(tf!("“{}”：已还原。原有的 Windows 启动项为禁用状态。", "“{}”: Restored. The original Windows startup entry was disabled.", it.name));
                }
                Some(Ok(s)) if !s.is_enabled() => {
                    if it.releasing {
                        notes.push(tf!("“{}”：上次还原未完成，仍由 LogonLoom 启动。", "“{}”: The last restore didn't finish. LogonLoom still starts it.", it.name));
                        it.pending = false;
                        it.releasing = false;
                        keep.push(it);
                        continue;
                    }
                    if let Some(o) = it.origin.as_mut() {
                        o.disabled = s;
                    }
                    it.pending = false;
                    notes.push(tf!("“{}”：已添加到启动计划。", "“{}”: Added to the startup plan.", it.name));
                    keep.push(it);
                }
                Some(Ok(_)) | None => {
                    notes.push(tf!("“{}”：Windows 启动项已启用，已从启动计划中移除。", "“{}”: The Windows startup entry is on, so it was removed from the startup plan.", it.name));
                }
                Some(Err(e)) => {
                    // Cannot tell: keep it pending (never launched) and say so.
                    notes.push(tf!("“{}”：更改未完成，无法读取原有的启动项：{}", "“{}”: The change is incomplete because the original entry couldn't be read: {}", it.name, e));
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
        return managed.then(|| t("找不到 LogonLoom 的登录任务。启动计划中的应用不会在登录时启动。", "The LogonLoom sign-in task is missing. Apps in the startup plan won't start.").into());
    };
    if !ti.enabled {
        return Some(t("LogonLoom 的登录任务已禁用。", "The LogonLoom sign-in task is disabled.").into());
    }
    let Some(a) = ti.exec_actions.iter().find(|a| exe_matches(&a.path)) else {
        return Some(tf!("登录任务指向其他位置的 LogonLoom。\n{}", "The sign-in task points to LogonLoom in another location.\n{}", ti.exec_actions.iter().map(|a| a.path.clone()).collect::<Vec<_>>().join(", ")));
    };
    // Exactly how `main` reads it: first argument, case-sensitive.
    if a.args.split_whitespace().next() != Some("--autostart") {
        return Some(tf!("LogonLoom 登录任务的参数无效（{}），应为 --autostart。", "The LogonLoom sign-in task has invalid arguments ({}). Expected --autostart.", a.args));
    }
    if ti.highest && crate::elevate::splits_token() {
        return Some(t("LogonLoom 的登录任务设为以最高权限运行，因此不会启动任何应用。请在“设置”中重新打开“登录时启动 LogonLoom”。", "The LogonLoom sign-in task runs with highest privileges, so it won't start any apps. In Settings, turn Start LogonLoom when I sign in off and on again.").into());
    }
    let mut logon = ti.triggers.iter().filter(|tr| tr.0 == tasks::TRIGGER_LOGON && tr.1).peekable();
    if logon.peek().is_none() {
        return Some(t("LogonLoom 的登录任务缺少已启用的“登录时”触发器。", "The LogonLoom sign-in task has no enabled sign-in trigger.").into());
    }
    // Of somebody else? (No name: anyone's sign-in. A name Windows cannot look up proves nothing.)
    let me = core::session::token_sid();
    let other = |who: &str| !who.is_empty() && me.is_some() && core::session::sid_of(who).is_some_and(|s| Some(s) != me);
    if other(&ti.user_id) || logon.all(|tr| other(&tr.3)) {
        return Some(tf!("LogonLoom 的登录任务属于其他用户（{}）。", "The LogonLoom sign-in task belongs to another user ({}).", ti.user_id));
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
        Some(p) => Err(tf!("无法验证新建的登录任务：{}", "Couldn't verify the new sign-in task: {}", p)),
    }
}

/// Refuses while programs are handed to LogonLoom (they would silently stop starting), unless `force`.
pub fn uninstall_self_task(force: bool) -> Result<(), String> {
    let _op = op_lock()?;
    if !force {
        let names: Vec<String> = ManagedConfig::try_load()?.items.iter().filter(|i| i.origin.is_some()).map(|i| i.name.clone()).collect();
        if !names.is_empty() {
            return Err(tf!("启动计划中仍有应用（{}）。请先还原这些应用，然后关闭此选项。", "The startup plan still has apps ({}). Restore them first, then turn this off.", names.join("、")));
        }
    }
    match tasks::delete_task(SELF_TASK) {
        Ok(()) => Ok(()),
        Err(e) if e.code().0 as u32 == 0x80070002 => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}
