//! Every on/off change goes through here: snapshot → pending record → write → read back → completed.
//! Undo is three-way: only restores when the value is still what we wrote.

pub use base64_lite as b64;
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};

use crate::core::{self, paths, t};
use crate::inventory::{approved, ApprovedRef, SourceKind, StartupEntry};
use crate::tasks;
use crate::tf;

/// Tiny base64 so we do not need another crate.
pub mod base64_lite {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    pub fn enc(d: &[u8]) -> String {
        let mut s = String::new();
        for c in d.chunks(3) {
            let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
            let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
            for i in 0..4 {
                if i <= c.len() { s.push(A[(n >> (18 - 6 * i) & 63) as usize] as char) } else { s.push('=') }
            }
        }
        s
    }
    pub fn dec(s: &str) -> Option<Vec<u8>> {
        let mut out = vec![];
        let v: Vec<u8> = s.bytes().filter(|&c| c != b'=').map(|c| A.iter().position(|&x| x == c).map(|p| p as u8)).collect::<Option<_>>()?;
        for c in v.chunks(4) {
            let mut n = 0u32;
            for (i, &x) in c.iter().enumerate() {
                n |= (x as u32) << (18 - 6 * i);
            }
            for i in 0..c.len().saturating_sub(1) {
                out.push((n >> (16 - 8 * i)) as u8);
            }
        }
        Some(out)
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action { Disable, Enable, TakeOver, Release, AutoReclaim, Undo }

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status { Pending, Completed, Failed, Undone, Conflict, Cancelled }

/// The native switch of one entry at one moment.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct Switch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approved: Option<ApprovedRef>,
    /// StartupApproved value bytes (base64); None = value absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_enabled: Option<bool>,
    /// Service name, its start type (2 automatic, 3 manual, 4 disabled) and "automatic, delayed".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<u32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delayed: bool,
}

/// Why a write did not happen.
pub enum Fail { Denied, Other(String) }

impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Self {
        if e.kind() == std::io::ErrorKind::PermissionDenied { Fail::Denied } else { Fail::Other(e.to_string()) }
    }
}

impl From<windows::core::Error> for Fail {
    fn from(e: windows::core::Error) -> Self {
        if e.code() == windows::Win32::Foundation::E_ACCESSDENIED { Fail::Denied } else { Fail::Other(e.to_string()) }
    }
}

impl Switch {
    pub fn data_bytes(&self) -> Option<Vec<u8>> {
        self.data.as_deref().and_then(b64::dec)
    }
    pub fn describe(&self) -> String {
        if let Some(p) = &self.task_path {
            return format!("{p}: {}", if self.task_enabled == Some(true) { t("启用", "Enable") } else { t("禁用", "Disable") });
        }
        if self.service.is_some() {
            return crate::inventory::services::start_text(self.start.unwrap_or(99), self.delayed).into();
        }
        approved::hex(self.data_bytes().as_deref())
    }
    /// The same on/off value, whatever it belongs to.
    pub fn same(&self, o: &Switch) -> bool {
        self.task_enabled == o.task_enabled && self.data == o.data && self.start == o.start && self.delayed == o.delayed
    }
    /// The same switch in Windows, whatever its value.
    pub fn same_place(&self, o: &Switch) -> bool {
        self.approved == o.approved && self.task_path == o.task_path && self.service == o.service
    }
    /// For the log.
    pub fn place(&self) -> String {
        self.task_path.clone().or(self.service.clone()).or(self.approved.as_ref().map(|a| format!("{}\\{}", a.sub_key, a.value_name))).unwrap_or_default()
    }
    /// Certainly out of reach for a normal user. (Tasks differ one by one: there the attempt tells.)
    fn needs_admin(&self) -> bool {
        self.service.is_some() || self.approved.as_ref().is_some_and(|a| a.machine)
    }
    pub fn is_enabled(&self) -> bool {
        if self.task_path.is_some() {
            return self.task_enabled == Some(true);
        }
        if self.service.is_some() {
            return self.start == Some(2);
        }
        approved::parse(self.data_bytes().as_deref()) != crate::inventory::NativeState::Disabled
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Record {
    pub op_id: String,
    pub at: DateTime<Local>,
    pub entry_id: String,
    pub entry_name: String,
    pub source: String,
    pub action: Action,
    pub status: Status,
    pub before: Switch,
    pub after: Switch,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_item: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub undo_of: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub error: String,
}

/// Current switch of an entry.
pub fn capture(e: &StartupEntry) -> Result<Switch, String> {
    match e.kind {
        SourceKind::Task => {
            let en = tasks::get_enabled(&e.location).map_err(|x| x.to_string())?;
            Ok(Switch { task_path: Some(e.location.clone()), task_enabled: Some(en), ..Default::default() })
        }
        SourceKind::Service => read_like(&Switch { service: Some(e.value_name.clone()), ..Default::default() }),
        _ => {
            let a = e.approved.clone().ok_or_else(|| t("此项目不支持启用或禁用。", "This item can't be enabled or disabled.").to_string())?;
            let d = approved::try_read(&a).map_err(|x| tf!("无法读取当前状态：{}", "Couldn't read the current state: {}", x))?;
            Ok(Switch { approved: Some(a), data: d.map(|x| b64::enc(&x)), ..Default::default() })
        }
    }
}

/// Read the live value at the same place a stored switch points to.
pub fn read_like(s: &Switch) -> Result<Switch, String> {
    if let Some(p) = &s.task_path {
        let en = tasks::get_enabled(p).map_err(|x| x.to_string())?;
        return Ok(Switch { task_path: Some(p.clone()), task_enabled: Some(en), ..Default::default() });
    }
    if let Some(n) = &s.service {
        let (start, delayed) = crate::inventory::services::read_start(n).map_err(|x| tf!("无法读取当前状态：{}", "Couldn't read the current state: {}", x))?;
        return Ok(Switch { service: Some(n.clone()), start: Some(start), delayed, ..Default::default() });
    }
    let a = s.approved.clone().ok_or("empty switch")?;
    let d = approved::try_read(&a).map_err(|x| tf!("无法读取当前状态：{}", "Couldn't read the current state: {}", x))?;
    Ok(Switch { approved: Some(a), data: d.map(|x| b64::enc(&x)), ..Default::default() })
}

/// Write with the rights this process has.
pub fn apply(s: &Switch) -> Result<(), Fail> {
    if let Some(p) = &s.task_path {
        return Ok(tasks::set_enabled(p, s.task_enabled == Some(true))?);
    }
    if let Some(n) = &s.service {
        return Ok(crate::inventory::services::set_start(n, s.start.unwrap_or(99), s.delayed)?);
    }
    let a = s.approved.as_ref().ok_or(Fail::Other("empty switch".into()))?;
    Ok(approved::write(a, s.data_bytes().as_deref())?)
}

/// Write, with administrator rights when that is what it takes. `ask`: the user is there and has just
/// asked for this; work in the background never raises a prompt.
fn apply_asking(from: &Switch, to: &Switch, ask: bool) -> Result<(), String> {
    let refused = || Err(t("此更改需要管理员权限。", "This change needs administrator rights.").to_string());
    if to.needs_admin() && !crate::elevate::is_elevated() {
        return if ask { crate::elevate::change(from, to) } else { refused() };
    }
    match apply(to) {
        Ok(()) => Ok(()),
        Err(Fail::Denied) if ask => crate::elevate::change(from, to),
        Err(Fail::Denied) => refused(),
        Err(Fail::Other(e)) => Err(e),
    }
}

/// The switch that means on/off for this entry, keeping the same location.
pub fn target(before: &Switch, enabled: bool) -> Switch {
    if before.task_path.is_some() {
        return Switch { task_enabled: Some(enabled), ..before.clone() };
    }
    if before.service.is_some() {
        // Off = manual, not disabled: whatever needs the service can still start it.
        return Switch { start: Some(if enabled { 2 } else { 3 }), delayed: false, ..before.clone() };
    }
    Switch { data: Some(b64::enc(&approved::compose(enabled))), ..before.clone() }
}

pub fn set_enabled(e: &StartupEntry, enabled: bool, action: Action, managed_item: Option<&str>, note: &str) -> Result<Record, String> {
    if !e.can_toggle {
        return Err(if e.toggle_block.is_empty() { t("无法启用或禁用此项目。", "This item can't be enabled or disabled.").into() } else { e.toggle_block.clone() });
    }

    let before = capture(e)?;
    let mut after = target(&before, enabled);
    // A service goes back to the kind of automatic start it had.
    if enabled && after.service.is_some() {
        if let Some(r) = history().into_iter().find(|r| r.entry_id == e.id && r.status == Status::Completed && r.before.start == Some(2)) {
            after.delayed = r.before.delayed;
        }
    }
    write(&e.id, &e.name, &e.source_label, action, before, after, managed_item, None, note)
}

/// Journal-first write with read-back verification and best-effort rollback.
#[allow(clippy::too_many_arguments)]
pub fn write(entry_id: &str, name: &str, source: &str, action: Action, before: Switch, after: Switch, managed_item: Option<&str>, undo_of: Option<&str>, note: &str) -> Result<Record, String> {
    let mut rec = Record {
        op_id: core::new_id(), at: Local::now(), entry_id: entry_id.into(), entry_name: name.into(), source: source.into(), action, status: Status::Pending,
        before: before.clone(), after: after.clone(), managed_item: managed_item.map(Into::into), undo_of: undo_of.map(Into::into), note: note.into(), error: String::new(),
    };
    // Refuse to change anything we could not record first.
    core::append_jsonl(&paths::changes(), &rec).map_err(|e| tf!("无法写入更改历史记录，未进行更改：{}", "Nothing was changed because the change history couldn't be written: {}", e))?;
    // Undoing to the value that is already there writes nothing.
    let result = if before.same(&after) { Ok(()) } else { apply_asking(&before, &after, action != Action::AutoReclaim) }.and_then(|_| {
        let now = read_like(&after)?;
        if !now.same(&after) {
            // Someone else wrote in between: their value stays.
            return Err(tf!("无法验证更改：{}", "Couldn't verify the change: {}", now.describe()));
        }
        Ok(())
    });
    match result {
        Ok(()) => {
            rec.status = Status::Completed;
            rec.at = Local::now();
            let _ = core::append_jsonl(&paths::changes(), &rec);
            core::log(format!("change {:?} {} {} -> {}", action, entry_id, before.describe(), after.describe()));
            Ok(rec)
        }
        // It may still happen: the record stays open, and `recover_pending` closes it by what Windows says.
        Err(err) if err == crate::elevate::unfinished() => Err(err),
        Err(err) => {
            if err == crate::elevate::cancelled() {
                rec.status = Status::Cancelled;
            } else {
                rec.status = Status::Failed;
                rec.error = err.clone();
            }
            rec.at = Local::now();
            let _ = core::append_jsonl(&paths::changes(), &rec);
            Err(err)
        }
    }
}

/// Latest state of each operation, newest first.
pub fn history() -> Vec<Record> {
    let mut latest: Vec<Record> = vec![];
    let mut index = std::collections::HashMap::new();
    for r in core::read_jsonl::<Record>(&paths::changes()) {
        match index.get(&r.op_id) {
            Some(&i) => latest[i] = r,
            None => {
                index.insert(r.op_id.clone(), latest.len());
                latest.push(r);
            }
        }
    }
    // Mark undone operations.
    let undone: Vec<String> = latest.iter().filter(|r| r.action == Action::Undo && r.status == Status::Completed).filter_map(|r| r.undo_of.clone()).collect();
    for r in latest.iter_mut() {
        if undone.contains(&r.op_id) && r.status == Status::Completed {
            r.status = Status::Undone;
        }
    }
    // Where the user said no, nothing happened.
    latest.retain(|r| r.status != Status::Cancelled);
    latest.reverse();
    latest
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict { Restore, AlreadyRestored, Conflict }

/// before = A, what we wrote = B, now = C. Strict: only an exact match counts as ours.
pub fn judge(a: &Switch, b: &Switch, c: &Switch) -> Verdict {
    if c.same(b) {
        Verdict::Restore
    } else if c.same(a) {
        Verdict::AlreadyRestored
    } else {
        Verdict::Conflict
    }
}

/// For Release only: the entry belongs to LogonLoom while managed, so a re-stamped value that is still
/// "off" (same on/off as what we wrote) may be handed back. Anything switched on meanwhile is a conflict.
pub fn judge_release(a: &Switch, b: &Switch, c: &Switch) -> Verdict {
    match judge(a, b, c) {
        Verdict::Conflict if a.task_path.is_none() && !c.is_enabled() && !b.is_enabled() && c.data.is_some() && b.data.is_some() => Verdict::Restore,
        v => v,
    }
}

pub fn undo(op_id: &str) -> Result<String, String> {
    let rec = history().into_iter().find(|r| r.op_id == op_id).ok_or(t("找不到此记录。", "Record not found."))?;
    if rec.status != Status::Completed {
        return Err(t("只能撤销已完成的更改。", "Only completed changes can be undone.").into());
    }
    if matches!(rec.action, Action::TakeOver | Action::Release) {
        return Err(t("请在启动计划中使用“还原”。", "Use Restore in the startup plan.").into());
    }
    // Serialised with take-over, release and auto-reclaim.
    let _op = crate::takeover::op_lock()?;
    let plan = crate::orchestrate::ManagedConfig::try_load()?;
    let item = plan.items.iter().find(|i| i.origin.as_ref().is_some_and(|o| o.entry_id == rec.entry_id));
    // It became a custom app since: its Windows entry was gone, and nobody else would start it.
    if rec.action == Action::AutoReclaim && item.is_none() && plan.items.iter().any(|i| Some(i.id.as_str()) == rec.managed_item.as_deref()) {
        return Err(t("此应用现为自定义应用，由 LogonLoom 启动，因此未执行撤销。", "This is now a custom app that LogonLoom starts, so this wasn't undone.").into());
    }
    if let Some(o) = item.and_then(|i| i.origin.as_ref()) {
        if rec.action != Action::AutoReclaim {
            return Err(t("此应用现由启动计划管理。请在启动计划中使用“还原”。", "This app is now managed by the startup plan. Use Restore there.").into());
        }
        if crate::inventory::entry_exists(&o.entry_id, &o.location, &o.value_name) == Some(false) {
            return Err(t("原有的 Windows 启动项已不存在，因此未执行撤销。此应用仍由 LogonLoom 启动。", "The original Windows startup entry no longer exists, so this wasn't undone. LogonLoom still starts the app.").into());
        }
    }
    let now = read_like(&rec.after)?;
    let verdict = judge(&rec.before, &rec.after, &now);
    // Undoing an auto-reclaim hands starting back to Windows, so LogonLoom must stop starting the item
    // too (and stop reclaiming it). Windows first: cut short in between, both are on, which a logon run
    // recognises (it leaves the program to Windows) and auto-reclaim tidies up. The other order could
    // leave nobody to start it.
    let pause = || -> Result<(), String> {
        let Some(mid) = rec.managed_item.as_deref().filter(|_| rec.action == Action::AutoReclaim) else { return Ok(()) };
        crate::orchestrate::ManagedConfig::update(|c| {
            if let Some(i) = c.items.iter_mut().find(|i| i.id == mid) {
                i.auto_reclaim = false;
                i.enabled = false;
            }
            Ok(())
        })
        .map(|_| ())
        .map_err(|e| tf!("Windows 启动项已启用，但无法禁用启动计划中的对应项目：{}", "The Windows startup entry is on, but the startup plan item couldn't be disabled: {}", e))
    };
    match verdict {
        Verdict::Conflict => Err(tf!("此设置已被其他应用更改（当前为 {}）。为避免覆盖，未执行撤销。", "Another app changed this setting (now {}), so it wasn't undone.", now.describe())),
        Verdict::AlreadyRestored => {
            write(&rec.entry_id, &rec.entry_name, &rec.source, Action::Undo, now.clone(), now, rec.managed_item.as_deref(), Some(&rec.op_id), t("已是原状态", "Already in the original state"))?;
            pause()?;
            Ok(t("已是更改前的状态。", "Already in the original state.").into())
        }
        Verdict::Restore => {
            write(&rec.entry_id, &rec.entry_name, &rec.source, Action::Undo, now, rec.before.clone(), rec.managed_item.as_deref(), Some(&rec.op_id), "")?;
            pause()?;
            Ok(if rec.action == Action::AutoReclaim { t("已撤销更改。此应用由 Windows 启动，启动计划中的对应项目已禁用。", "Change undone. Windows starts this app, and it's disabled in the startup plan.") } else { t("已撤销更改。", "Change undone.") }.into())
        }
    }
}

/// Is a change of this item perhaps still going on: an approved helper that answered too late? It does not
/// outlive the PC, and not its three minutes.
pub fn in_flight(managed_item: &str) -> bool {
    let since = (Local::now() - chrono::Duration::minutes(3)).max(core::session::boot_time());
    history().iter().any(|r| r.status == Status::Pending && r.managed_item.as_deref() == Some(managed_item) && r.at > since)
}

/// After a crash: any record whose last state is Pending is checked against the registry.
/// `older_than`: leave alone what may still be in progress (a permission prompt can stay open for minutes).
pub fn recover_pending(older_than: chrono::Duration) -> Vec<String> {
    let mut notes = vec![];
    for r in history().into_iter().filter(|r| r.status == Status::Pending && Local::now() - r.at > older_than) {
        let mut fixed = r.clone();
        fixed.at = Local::now();
        let now = match read_like(&r.after) {
            Ok(now) => now,
            // After a day it is not a passing trouble: what it was about (a task, a service) is gone.
            Err(e) if Local::now() - r.at > chrono::Duration::days(1) => {
                fixed.status = Status::Failed;
                fixed.error = e;
                let _ = core::append_jsonl(&paths::changes(), &fixed);
                continue;
            }
            Err(_) => continue,
        };
        if now.same(&r.after) {
            fixed.status = Status::Completed;
            fixed.note = t("LogonLoom 意外退出后，已确认更改生效", "Confirmed after an unexpected exit").into();
        } else {
            fixed.status = Status::Failed;
            fixed.error = t("LogonLoom 意外退出，更改未生效", "Not applied because of an unexpected exit").into();
        }
        let _ = core::append_jsonl(&paths::changes(), &fixed);
        notes.push(format!("{}: {:?}", r.entry_name, fixed.status));
    }
    notes
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn b64_roundtrip() {
        for d in [vec![], vec![1], vec![1, 2], vec![1, 2, 3], vec![3, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8]] {
            assert_eq!(b64::dec(&b64::enc(&d)).unwrap(), d);
        }
    }
}
