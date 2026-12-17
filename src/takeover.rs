//! Take an autostart entry under LogonLoom (original entry kept, only switched off) and hand it back.
//! Plus LogonLoom's own logon task.

use crate::changes::{self, Action, Switch, Verdict};
use crate::core::{self, paths, t};
use crate::inventory::{NativeState, SourceKind, StartupEntry};
use crate::orchestrate::{Group, ManagedConfig, ManagedItem, Origin, Target, TargetKind};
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

pub fn take(e: &StartupEntry, cfg: &mut ManagedConfig, group: Group, delay: u32) -> Result<ManagedItem, String> {
    take_inner(e, cfg, group, delay, true)
}

/// `require_self_task` is false only in self-tests.
pub fn take_inner(e: &StartupEntry, cfg: &mut ManagedConfig, group: Group, delay: u32, require_self_task: bool) -> Result<ManagedItem, String> {
    if !e.can_take_over {
        return Err(if e.toggle_block.is_empty() { t("这个入口暂不支持接管", "this entry cannot be taken over yet").into() } else { e.toggle_block.clone() });
    }
    if cfg.items.iter().any(|i| i.origin.as_ref().map(|o| o.entry_id == e.id).unwrap_or(false)) {
        return Err(t("已经接管过了", "already managed").into());
    }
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
    item.order = cfg.items.len() as i32;
    // An entry that was off stays off.
    item.enabled = was_on;
    item.origin = Some(Origin {
        entry_id: e.id.clone(), source: e.source_label.clone(), location: e.location.clone(), value_name: e.value_name.clone(),
        take_over_op: String::new(), original: before.clone(), disabled: before.clone(),
    });
    // Save first (not yet effective), then switch the Windows entry off.
    cfg.items.push(item.clone());
    cfg.save()?;
    let res = if was_on {
        changes::set_enabled(e, false, Action::TakeOver, Some(&item.id), t("接管到 LogonLoom", "taken over by LogonLoom")).map(|r| (r.op_id, r.after))
    } else {
        Ok((String::new(), before.clone()))
    };
    match res {
        Ok((op, after)) => {
            let it = cfg.items.iter_mut().find(|i| i.id == item.id).unwrap();
            let o = it.origin.as_mut().unwrap();
            o.take_over_op = op;
            o.disabled = after;
            let out = it.clone();
            cfg.save()?;
            Ok(out)
        }
        Err(err) => {
            cfg.items.retain(|i| i.id != item.id);
            let _ = cfg.save();
            Err(err)
        }
    }
}

/// Give the entry back to Windows exactly as it was before take-over, then remove the item.
pub fn release(item_id: &str, cfg: &mut ManagedConfig) -> Result<String, String> {
    let item = cfg.items.iter().find(|i| i.id == item_id).cloned().ok_or(t("找不到这一项", "item not found"))?;
    let msg = match &item.origin {
        None => t("自定义项目已删除。", "Custom item removed.").to_string(),
        Some(o) => {
            let now: Switch = changes::read_like(&o.original)?;
            match changes::judge(&o.original, &o.disabled, &now) {
                Verdict::Conflict => {
                    return Err(tf!("原入口在接管后被别的程序改过（现在 {}），为避免覆盖没有释放。", "The original entry was changed after take-over (now {}); not released.", now.describe()));
                }
                Verdict::AlreadyRestored => t("原入口已经是接管前的状态。", "Original entry already restored.").to_string(),
                Verdict::Restore => {
                    changes::write(&o.entry_id, &item.name, &o.source, Action::Release, now, o.original.clone(), Some(&item.id), None, t("从 LogonLoom 释放", "released from LogonLoom"))?;
                    t("已交还给 Windows（恢复到接管前的状态）。", "Handed back to Windows (restored to the pre-take-over state).").to_string()
                }
            }
        }
    };
    cfg.items.retain(|i| i.id != item.id);
    for other in cfg.items.iter_mut() {
        other.depends_on.retain(|d| d != &item.id && !d.eq_ignore_ascii_case(&item.name));
    }
    cfg.save()?;
    Ok(msg)
}

// ---------------------------------------------------------------- own logon task

fn exe_matches(p: &str) -> bool {
    let a = core::expand_env(p.trim_matches('"')).to_lowercase();
    a == paths::exe().to_string_lossy().to_lowercase()
}

pub fn self_task_installed() -> bool {
    tasks::find(SELF_TASK).map(|t| t.enabled && t.exec_actions.iter().any(|a| exe_matches(&a.path))).unwrap_or(false)
}

pub fn self_task_problem() -> Option<String> {
    let ti = tasks::find(SELF_TASK)?;
    if !ti.enabled {
        return Some(t("LogonLoom 的登录任务被停用了", "LogonLoom's logon task is disabled").into());
    }
    if !ti.exec_actions.iter().any(|a| exe_matches(&a.path)) {
        return Some(tf!("LogonLoom 的登录任务指向别的位置：{}", "LogonLoom's logon task points elsewhere: {}", ti.exec_actions.iter().map(|a| a.path.clone()).collect::<Vec<_>>().join(", ")));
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
    Ok(())
}

pub fn uninstall_self_task() -> Result<(), String> {
    match tasks::delete_task(SELF_TASK) {
        Ok(()) => Ok(()),
        Err(e) if e.code().0 as u32 == 0x80070002 => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}
