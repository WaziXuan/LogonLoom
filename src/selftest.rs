//! `logonloom --selftest [pure|orchestrate|system]`
//! All data goes to a temporary folder; registry writes touch only values named LogonLoomSelfTest*.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use winreg::enums::*;
use winreg::RegKey;

use crate::changes::{self, judge, Switch, Verdict};
use crate::core::{self, paths, split_command};
use crate::inventory::{self, approved, ApprovedRef, NativeState};
use crate::orchestrate::*;
use crate::takeover;

struct T {
    pass: usize,
    fail: usize,
}

impl T {
    fn check(&mut self, name: &str, ok: bool, detail: impl std::fmt::Debug) {
        if ok {
            self.pass += 1;
            println!("  ok   {name}");
        } else {
            self.fail += 1;
            println!("  FAIL {name}: {detail:?}");
        }
    }
}

pub fn run(which: Option<&str>) -> i32 {
    // For proofs/scripts.py.
    if which == Some("table") {
        crate::scripts::print_table();
        return 0;
    }
    if which == Some("apps") {
        crate::apps::print();
        return 0;
    }
    if which == Some("waiting") {
        crate::orchestrate::print_waiting();
        return 0;
    }
    let tmp = std::env::temp_dir().join(format!("LogonLoom-selftest-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&tmp);
    paths::set_root(tmp.clone());
    paths::ensure();
    let mut t = T { pass: 0, fail: 0 };
    let all = which.is_none();
    if all || which == Some("pure") {
        println!("[pure]");
        pure(&mut t);
    }
    if all || which == Some("orchestrate") {
        println!("[orchestrate]");
        orchestrate(&mut t);
    }
    if all || which == Some("system") {
        println!("[system]");
        system(&mut t, &tmp);
    }
    println!("== {} passed, {} failed (data in {})", t.pass, t.fail, tmp.display());
    if t.fail == 0 {
        let _ = std::fs::remove_dir_all(&tmp);
    }
    if t.fail == 0 { 0 } else { 1 }
}

// ---------------------------------------------------------------- pure logic

fn pure(t: &mut T) {
    let fake = |files: &'static [&'static str]| move |p: &str| files.iter().any(|f| f.eq_ignore_ascii_case(p));
    let ex = fake(&[r"C:\Program Files\App\app.exe", r"C:\Tools\x.exe"]);
    let p = split_command(r#""C:\Program Files\App\app.exe" --hidden"#, &ex);
    t.check("quoted path", p.exe.as_deref() == Some(r"C:\Program Files\App\app.exe") && p.args == "--hidden" && !p.ambiguous, &p);
    let p = split_command(r"C:\Program Files\App\app.exe /bg", &ex);
    t.check("unquoted path with spaces", p.exe.as_deref() == Some(r"C:\Program Files\App\app.exe") && p.args == "/bg" && p.ambiguous, &p);
    let p = split_command(r"C:\Tools\x -a -b", &ex);
    t.check("missing .exe extension", p.exe.as_deref() == Some(r"C:\Tools\x.exe") && p.args == "-a -b", &p);

    t.check("approved: absent = enabled", approved::parse(None) == NativeState::Enabled, "");
    t.check("approved: 02 = enabled", approved::parse(Some(&[2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0])) == NativeState::Enabled, "");
    t.check("approved: 03 = disabled", approved::parse(Some(&[3, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8])) == NativeState::Disabled, "");
    t.check("approved: 06/07", approved::parse(Some(&[6; 12])) == NativeState::Enabled && approved::parse(Some(&[7; 12])) == NativeState::Disabled, "");
    let c = approved::compose(false);
    t.check("compose disabled has FILETIME", c.len() == 12 && c[0] == 3 && c[4..].iter().any(|&b| b != 0), &c);

    for line in ["process clash-verge.exe", "tcp 127.0.0.1:7897 x3", "url https://www.gstatic.com/generate_204 proxy=http://127.0.0.1:7897 expect=204"] {
        let c = Condition::parse(line);
        t.check(&format!("condition round-trip: {line}"), c.as_ref().map(|c| c.to_string() == line).unwrap_or(false), &c);
    }
    let tcp = Condition::parse("tcp localhost:2048").unwrap();
    t.check("tcp default needs 2 consecutive", tcp.consecutive == 2, tcp.consecutive);
    for bad in ["tcp nohost", "url ftp://x", "url https://x proxy=socks4://y", "ping 1.1.1.1", "tcp a:99999"] {
        t.check(&format!("rejects: {bad}"), Condition::parse(bad).is_err(), bad);
    }

    let mut cfg = ManagedConfig::default();
    let mk = |n: &str, deps: &[&str]| {
        let mut i = ManagedItem::new(n, Target { kind: TargetKind::Exe, path: format!(r"C:\{n}.exe"), args: String::new(), work_dir: String::new(), ps_bypass: false, use_pwsh: false });
        i.depends_on = deps.iter().map(|s| s.to_string()).collect();
        i
    };
    cfg.items = vec![mk("a", &["b"]), mk("b", &["c"]), mk("c", &[])];
    t.check("no cycle", cfg.find_cycle().is_none() && cfg.validate().is_empty(), cfg.validate());
    cfg.items[2].depends_on = vec!["a".into()];
    let cyc = cfg.find_cycle();
    t.check("cycle found", cyc.as_ref().map(|c| c.len() == 4).unwrap_or(false), &cyc);
    cfg.items[2].depends_on = vec!["nope".into()];
    t.check("unknown dependency reported", cfg.validate().iter().any(|e| e.contains("nope")), cfg.validate());

    t.check("duration PT1M30S", crate::tasks::parse_duration("PT1M30S") == Some(Duration::from_secs(90)), "");
    t.check("duration P1DT2H", crate::tasks::parse_duration("P1DT2H") == Some(Duration::from_secs(93600)), "");

    let sw = |d: &str| Switch { approved: Some(ApprovedRef { machine: false, sub_key: "Run".into(), value_name: "x".into() }), data: Some(d.into()), ..Default::default() };
    let none = Switch { approved: Some(ApprovedRef { machine: false, sub_key: "Run".into(), value_name: "x".into() }), ..Default::default() };
    let (a, b) = (none.clone(), sw("AwAAAAAAAAAAAAAA"));
    t.check("undo: unchanged since → restore", judge(&a, &b, &b) == Verdict::Restore, "");
    t.check("undo: already original", judge(&a, &b, &a) == Verdict::AlreadyRestored, "");
    t.check("undo: someone re-enabled with 02 → conflict", judge(&a, &b, &sw("AgAAAAAAAAAAAAAA")) == Verdict::Conflict, "");
    t.check("undo is strict: a re-stamped 03 counts as changed", judge(&a, &b, &sw("AwAAAAECAwQFBgcI")) == Verdict::Conflict, "");
    t.check("release: Explorer re-stamped 03 → still ours", changes::judge_release(&a, &b, &sw("AwAAAAECAwQFBgcI")) == Verdict::Restore, "");
    t.check("release: re-enabled 02 → conflict", changes::judge_release(&a, &b, &sw("AgAAAAAAAAAAAAAA")) == Verdict::Conflict, "");
}

// ---------------------------------------------------------------- coordinator with fakes

struct FakeLauncher {
    log: Mutex<Vec<(String, Instant)>>,
    fail: Vec<String>,
    running: Vec<String>,
    active: AtomicUsize,
    peak: AtomicUsize,
    polls: AtomicUsize,
    hold: Duration,
}

impl Launcher for FakeLauncher {
    fn launch(&self, item: &ManagedItem) -> Result<Launched, String> {
        let n = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(n, Ordering::SeqCst);
        std::thread::sleep(self.hold);
        self.active.fetch_sub(1, Ordering::SeqCst);
        self.log.lock().unwrap().push((item.name.clone(), Instant::now()));
        // "flaky…" items fail twice, then start.
        let tries = self.log.lock().unwrap().iter().filter(|x| x.0 == item.name).count();
        if item.name.starts_with("flaky") && tries <= 2 {
            return Err("not yet".into());
        }
        if self.fail.contains(&item.name) { Err("boom".into()) } else { Ok(Launched { pid: Some(1), how: "fake".into() }) }
    }
    fn find_running(&self, item: &ManagedItem) -> Result<Option<(u32, String)>, String> {
        if item.name == "win-starts" {
            // "Windows" starts it a moment later.
            let n = self.polls.fetch_add(1, Ordering::SeqCst);
            return Ok((n >= 1).then(|| (43, item.name.clone())));
        }
        Ok(self.running.contains(&item.name).then(|| (42, item.name.clone())))
    }
    fn windows_starts(&self, item: &ManagedItem) -> bool {
        item.name.starts_with("win-")
    }
    fn windows_started(&self, item: &ManagedItem) -> bool {
        item.name == "win-done"
    }
}

/// tcp conditions on port 1 never pass; others pass after `after` checks.
struct FakeChecker {
    calls: AtomicUsize,
    after: usize,
}
impl Checker for FakeChecker {
    fn check(&self, c: &Condition, _budget: Duration) -> (bool, String) {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        if c.port == 1 {
            return (false, "never".into());
        }
        (n > self.after, format!("call {n}"))
    }
}

fn item(name: &str, group: Group, delay: u32, deps: &[&str]) -> ManagedItem {
    let mut i = ManagedItem::new(name, Target { kind: TargetKind::Exe, path: format!(r"C:\fake\{name}.exe"), args: String::new(), work_dir: String::new(), ps_bypass: false, use_pwsh: false });
    i.group = group;
    i.delay_seconds = delay;
    i.depends_on = deps.iter().map(|s| s.to_string()).collect();
    i.timeout_seconds = 3;
    i
}

fn orchestrate(t: &mut T) {
    let mut cfg = ManagedConfig::default();
    cfg.group_delays.insert(Group::Delayed, 1);
    cfg.max_concurrency = 2;
    let mut clash = item("clash", Group::High, 0, &[]);
    clash.ready_when = vec![Condition::parse("tcp 127.0.0.1:7897").unwrap()];
    let rc = item("claude-rc", Group::Medium, 0, &["clash"]);
    let watt = item("watt", Group::Medium, 1, &[]);
    let steam = item("steam", Group::Delayed, 0, &[]);
    let broken = item("broken", Group::Low, 0, &[]);
    let after_broken = item("after-broken", Group::Low, 0, &["broken"]);
    let mut never = item("never-ready", Group::Low, 0, &[]);
    never.ready_when = vec![Condition::parse("tcp 127.0.0.1:1").unwrap()];
    never.timeout_seconds = 1;
    let already = item("already", Group::Medium, 0, &[]);
    let mut off = item("off", Group::Medium, 0, &[]);
    off.enabled = false;
    let mut half = item("half-taken", Group::High, 0, &[]);
    half.pending = true;
    let flaky = item("flaky", Group::Low, 0, &[]);
    let after_flaky = item("after-flaky", Group::Low, 0, &["flaky"]);
    // Windows will start this one too: left to Windows, launched only when that does not happen.
    let both = item("win-starts", Group::Low, 0, &[]);
    let both_not = item("win-fails", Group::Low, 0, &[]);
    // A scheduled script that Windows ran and that has finished since.
    let done = item("win-done", Group::Low, 0, &[]);
    let mut old_flag = item("already-noskip", Group::Medium, 0, &[]);
    old_flag.skip_if_running = false;
    cfg.items = vec![steam, rc, clash, watt, broken, after_broken, never, already, off, half, flaky, after_flaky, both, both_not, done, old_flag];

    let fl = Arc::new(FakeLauncher { log: Mutex::new(vec![]), fail: vec!["broken".into()], running: vec!["already".into(), "already-noskip".into()], polls: AtomicUsize::new(0), active: AtomicUsize::new(0), peak: AtomicUsize::new(0), hold: Duration::from_millis(150) });
    let fc = Arc::new(FakeChecker { calls: AtomicUsize::new(0), after: 2 });
    let start = Instant::now();
    let mut co = Coordinator::new(cfg, fl.clone(), fc, chrono::Local::now(), "manual", "selftest");
    co.poll_min = Duration::from_millis(50);
    co.poll_max = Duration::from_millis(100);
    co.recheck_config = false;
    co.windows_grace = Duration::from_millis(1200);
    co.retry_waits = vec![Duration::from_millis(50), Duration::from_millis(100)];
    let co = Arc::new(co);
    let s = co.run(None);
    let log = fl.log.lock().unwrap().clone();
    let tries = |n: &str| log.iter().filter(|x| x.0 == n).count();
    t.check("a launch that fails twice is retried and starts", tries("flaky") == 3, tries("flaky"));
    t.check("…a permanent failure stops after three attempts", tries("broken") == 3, tries("broken"));
    t.check("its Windows entry is on again: left to Windows, not started twice", tries("win-starts") == 0, tries("win-starts"));
    t.check("…and started by us when Windows does not", tries("win-fails") == 1, tries("win-fails"));
    t.check("a task that Windows ran at sign-in and that has finished is not run again", tries("win-done") == 0 && s.last.values().any(|v| *v == ItemState::AlreadyRunning), tries("win-done"));
    t.check("a running program is never started again, whatever the old setting says", tries("already-noskip") == 0, tries("already-noskip"));
    let at = |n: &str| log.iter().find(|(x, _)| x == n).map(|(_, i)| i.duration_since(start).as_secs_f64());
    let last = |n: &str| s.last.values().zip(s.last.keys()).find(|(_, k)| co.summary.lock().unwrap().events.iter().any(|e| &e.item_id == *k && e.item_name == n)).map(|(v, _)| *v);
    let state = |n: &str| last(n);

    t.check("clash ready", state("clash") == Some(ItemState::Ready), state("clash"));
    t.check("claude-rc waits for clash readiness", matches!((at("clash"), at("claude-rc")), (Some(a), Some(b)) if b > a), (at("clash"), at("claude-rc")));
    t.check("watt delayed ~1s from base", at("watt").map(|x| x >= 0.95).unwrap_or(false), at("watt"));
    t.check("delayed group +1s", at("steam").map(|x| x >= 0.95).unwrap_or(false), at("steam"));
    t.check("failed launch reported", state("broken") == Some(ItemState::Failed), state("broken"));
    t.check("dependent of failed item blocked, not launched", state("after-broken") == Some(ItemState::Blocked) && at("after-broken").is_none(), state("after-broken"));
    t.check("readiness timeout", state("never-ready") == Some(ItemState::TimedOut), state("never-ready"));
    t.check("already running is skipped", state("already") == Some(ItemState::AlreadyRunning) && at("already").is_none(), state("already"));
    t.check("disabled item untouched", state("off") == Some(ItemState::Disabled) && at("off").is_none(), state("off"));
    t.check("half-finished take-over is never launched", at("half-taken").is_none(), at("half-taken"));
    t.check("concurrency limit 2", fl.peak.load(Ordering::SeqCst) <= 2, fl.peak.load(Ordering::SeqCst));
    t.check("whole run under 4s", start.elapsed() < Duration::from_secs(4), start.elapsed());
    slow_dependencies(t);
}

/// What an app waits for may take longer than the app's own time limit.
fn slow_dependencies(t: &mut T) {
    let run = |items: Vec<ManagedItem>, only: Option<&[String]>| {
        let mut cfg = ManagedConfig::default();
        cfg.items = items;
        let fl = Arc::new(FakeLauncher { log: Mutex::new(vec![]), fail: vec![], running: vec![], polls: AtomicUsize::new(0), active: AtomicUsize::new(0), peak: AtomicUsize::new(0), hold: Duration::ZERO });
        let mut co = Coordinator::new(cfg, fl.clone(), Arc::new(FakeChecker { calls: AtomicUsize::new(0), after: 0 }), chrono::Local::now(), "manual", "selftest");
        co.recheck_config = false;
        let start = Instant::now();
        let s = Arc::new(co).run(only);
        (s, fl.log.lock().unwrap().iter().map(|x| x.0.clone()).collect::<Vec<_>>(), start.elapsed())
    };
    let mut needs = item("needs-late", Group::High, 0, &["late"]);
    needs.timeout_seconds = 1;
    let (_, log, _) = run(vec![item("late", Group::Low, 2, &[]), needs], None);
    t.check("a dependency slower than the app's own time limit is waited for", log == ["late", "needs-late"], &log);
    // A loop (an old or hand-written file) still ends.
    let (mut a, mut b) = (item("loop-a", Group::High, 0, &["loop-b"]), item("loop-b", Group::High, 0, &["loop-a"]));
    (a.timeout_seconds, b.timeout_seconds) = (1, 1);
    let (_, log, took) = run(vec![a, b], None);
    t.check("a dependency loop ends at the time limit", log.is_empty() && took < Duration::from_secs(3), (&log, took));
    let one = item("now", Group::Delayed, 5, &[]);
    let id = one.id.clone();
    let (_, log, took) = run(vec![one], Some(&[id]));
    t.check("an app started by hand starts at once, whatever its delay", log == ["now"] && took < Duration::from_secs(2), (&log, took));
}

// ---------------------------------------------------------------- real system, harmless targets

fn system(t: &mut T, tmp: &Path) {
    // 1. Silent launch of a .ps1 and a .cmd: both must run and leave a marker.
    let ps1 = tmp.join("probe.ps1");
    let m1 = tmp.join("ps1.ok");
    std::fs::write(&ps1, format!("Set-Content -LiteralPath '{}' -Value ok", m1.display())).unwrap();
    let cmd = tmp.join("probe.cmd");
    let m2 = tmp.join("cmd.ok");
    std::fs::write(&cmd, format!("@echo ok> \"{}\"\r\n", m2.display())).unwrap();
    let l = SilentLauncher;
    for (f, m, bypass) in [(&ps1, &m1, true), (&cmd, &m2, false)] {
        let mut it = ManagedItem::new("probe", Target { kind: TargetKind::Script, path: f.to_string_lossy().into(), args: String::new(), work_dir: String::new(), ps_bypass: bypass, use_pwsh: false });
        it.skip_if_running = false;
        let r = l.launch(&it);
        let deadline = Instant::now() + Duration::from_secs(15);
        while !m.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        t.check(&format!("silent launch {}", f.extension().unwrap().to_string_lossy()), r.is_ok() && m.exists(), &r);
    }
    t.check("generic host never counts as running", matches!(l.find_running(&ManagedItem::new("x", Target { kind: TargetKind::Exe, path: r"C:\Windows\System32\cmd.exe".into(), args: String::new(), work_dir: String::new(), ps_bypass: false, use_pwsh: false })), Ok(None)), "");

    // Two runs at once (as a logon run and a click on "launch now") start a program only once.
    // Uses a harmless copy of this exe that just sleeps.
    let dummy = tmp.join("ll-selftest-sleeper.exe");
    std::fs::copy(std::env::current_exe().unwrap(), &dummy).unwrap();
    let dpath = dummy.to_string_lossy().to_string();
    let mut a = ManagedItem::new("sleeper", Target { kind: TargetKind::Exe, path: dpath.clone(), args: "--sleep 4".into(), work_dir: String::new(), ps_bypass: false, use_pwsh: false });
    let mut b = a.clone();
    a.id = "a".into();
    b.id = "b".into();
    b.running_match = "LL-selftest-sleeper.exe".into();
    let hs: Vec<_> = [a, b]
        .into_iter()
        .map(|it| {
            std::thread::spawn(move || {
                let mut cfg = ManagedConfig::default();
                cfg.items = vec![it];
                let mut co = Coordinator::new(cfg, Arc::new(SilentLauncher), Arc::new(NetChecker), chrono::Local::now(), "manual", "selftest");
                co.recheck_config = false;
                Arc::new(co).run(None).last.into_values().next()
            })
        })
        .collect();
    let mut states: Vec<_> = hs.into_iter().filter_map(|h| h.join().ok().flatten()).map(|s| format!("{s:?}")).collect();
    states.sort();
    let n = core::procs::in_session().iter().filter(|p| p.name.eq_ignore_ascii_case("ll-selftest-sleeper.exe")).count();
    t.check("two simultaneous runs start a program once", n == 1 && states == ["AlreadyRunning", "Started"], (n, &states));

    // 2. TCP condition against a local listener.
    let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = lst.local_addr().unwrap().port();
    let ok = NetChecker.check(&Condition::parse(&format!("tcp 127.0.0.1:{port}")).unwrap(), Duration::from_secs(2));
    drop(lst);
    t.check("tcp condition on a live port", ok.0, &ok);
    let bad = NetChecker.check(&Condition::parse("tcp 127.0.0.1:1").unwrap(), Duration::from_secs(2));
    t.check("tcp condition on a closed port", !bad.0, &bad);

    // A scheduled task joins the plan without being changed. (Any of this PC's: it is only read.)
    let scan = || inventory::scan(&inventory::ScanOptions { verify_signatures: false, mine_ids: &[], managed_origin_ids: &ManagedConfig::load().origin_ids() }).entries;
    let _ = ManagedConfig::default().save();
    if let Some(e) = scan().into_iter().find(|e| e.kind == inventory::SourceKind::Task && e.can_take_over) {
        let before = crate::tasks::find(&e.location).map(|x| format!("{:?}", (x.enabled, x.triggers)));
        let r = takeover::take_inner(&e, Group::High, 0, &|_| Ok(()), false);
        let seen = scan().into_iter().find(|x| x.id == e.id);
        t.check("a scheduled task joins the plan and is shown there, without a warning", r.is_ok() && seen.as_ref().is_some_and(|x| x.managed && !x.health_note.contains("启动两次") && !x.health_note.contains("twice")), (&e.name, r.as_ref().err()));
        t.check("…only once", takeover::take_inner(&e, Group::High, 0, &|_| Ok(()), false).is_err(), "");
        if let Ok(it) = r {
            let gone = takeover::release(&it.id);
            t.check("…and leaves it again; the task itself never changed", gone.is_ok() && ManagedConfig::load().items.is_empty() && crate::tasks::find(&e.location).map(|x| format!("{:?}", (x.enabled, x.triggers))) == before, &gone);
        }
    }
    let odd: Vec<_> = scan().into_iter().filter(|e| !e.can_take_over && e.take_block.is_empty()).map(|e| e.id).collect();
    t.check("whatever the plan cannot have says why", odd.is_empty(), &odd);

    // 3. HKCU Run value: disable, undo, take over, release — then remove everything.
    let name = "LogonLoomSelfTest";
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (run, _) = hkcu.create_subkey(r"Software\Microsoft\Windows\CurrentVersion\Run").unwrap();
    let target = core::system_dir().join("whoami.exe").to_string_lossy().to_string();
    run.set_value(name, &format!("\"{target}\" /?")).unwrap();
    let aref = ApprovedRef { machine: false, sub_key: "Run".into(), value_name: name.into() };
    let _ = approved::write(&aref, None);
    let find = || {
        let m = ManagedConfig::load();
        inventory::scan(&inventory::ScanOptions { verify_signatures: false, mine_ids: &[], managed_origin_ids: &m.origin_ids() }).entries.into_iter().find(|e| e.value_name == name && e.kind == inventory::SourceKind::Run && !e.machine)
    };
    let e = find();
    t.check("scan sees test Run value", e.as_ref().map(|e| e.state == NativeState::Enabled && e.can_toggle && e.exe.as_deref().map(|x| x.eq_ignore_ascii_case(&target)).unwrap_or(false)).unwrap_or(false), e.as_ref().map(|e| (&e.exe, e.state)));
    if let Some(e) = e {
        let r = changes::set_enabled(&e, false, changes::Action::Disable, None, "selftest");
        let now = approved::parse(approved::read(&aref).as_deref());
        t.check("disable writes StartupApproved 03", r.is_ok() && now == NativeState::Disabled, (&r.as_ref().err(), now));
        if let Ok(rec) = r {
            let u = changes::undo(&rec.op_id);
            t.check("undo restores 'absent'", u.is_ok() && approved::read(&aref).is_none(), &u);
            let h = changes::history();
            t.check("history shows undone", h.iter().any(|x| x.op_id == rec.op_id && x.status == changes::Status::Undone), h.len());
        }
        // Conflict: after disabling, someone sets 02 → undo must refuse.
        if let Ok(rec) = changes::set_enabled(&e, false, changes::Action::Disable, None, "selftest") {
            let _ = approved::write(&aref, Some(&approved::compose(true)));
            let u = changes::undo(&rec.op_id);
            t.check("undo refuses after outside change", u.is_err(), &u);
            let _ = approved::write(&aref, None);
        }
        // Take over then release.
        let e = find().unwrap();
        let _ = ManagedConfig::default().save();
        let tk = takeover::take_inner(&e, Group::High, 0, &|_| Ok(()), false);
        let off = approved::parse(approved::read(&aref).as_deref()) == NativeState::Disabled;
        t.check("take-over disables original, keeps the value", tk.is_ok() && off && run.get_value::<String, _>(name).is_ok(), &tk.as_ref().err());
        let e2 = find();
        t.check("scan marks it managed and mine", e2.as_ref().map(|e| e.managed && e.tier == inventory::Tier::Mine).unwrap_or(false), e2.as_ref().map(|e| (e.managed, e.tier)));
        if let Ok(it) = tk {

            let r = takeover::release(&it.id);
            t.check("release restores 'absent' and removes item", r.is_ok() && approved::read(&aref).is_none() && ManagedConfig::load().items.is_empty(), &r);
        }
        // A disabled entry stays disabled through take-over and release.
        let _ = approved::write(&aref, Some(&approved::compose(false)));
        let e = find().unwrap();
        let _ = ManagedConfig::default().save();
        if let Ok(it) = takeover::take_inner(&e, Group::High, 0, &|_| Ok(()), false) {
            t.check("taking over a disabled entry gives a disabled item", !it.enabled, it.enabled);

            let _ = takeover::release(&it.id);
            t.check("…and it is still disabled after release", approved::parse(approved::read(&aref).as_deref()) == NativeState::Disabled, "");
        } else {
            t.check("take over disabled entry", false, "failed");
        }
        // The Run value disappears while the program is managed: nothing to hand back to, so it stays ours.
        let _ = ManagedConfig::default().save();
        let _ = approved::write(&aref, None);
        let e = find().unwrap();
        if let Ok(it) = takeover::take_inner(&e, Group::High, 0, &|_| Ok(()), false) {
            let _ = run.delete_value(name);
            let r = takeover::release(&it.id);
            let items = ManagedConfig::load().items;
            t.check("release with the Windows entry gone keeps the item", r.is_err() && items.len() == 1 && items[0].origin.is_none() && !items[0].pending && items[0].enabled, (&r, items.len()));
            run.set_value(name, &format!("\"{target}\" /?")).unwrap();
        }
        // Crash recovery: leave an item half done in each direction and see who ends up starting it.
        // (direction, entry originally on, entry now on) -> still managed?
        for (releasing, was_on, now_on, keep) in [(false, true, false, true), (false, true, true, false), (true, true, false, true), (true, true, true, false), (true, false, false, false)] {
            let _ = ManagedConfig::default().save();
            let _ = approved::write(&aref, Some(&approved::compose(was_on)));
            let e = find().unwrap();
            let r = takeover::take_inner(&e, Group::High, 0, &|_| Ok(()), false);
            let _ = approved::write(&aref, Some(&approved::compose(now_on)));
            let _ = ManagedConfig::update(|c| {
                c.items[0].pending = true;
                c.items[0].releasing = releasing;
                Ok(())
            });
            takeover::recover();
            let items = ManagedConfig::load().items;
            let ok = r.is_ok() && if keep { items.len() == 1 && !items[0].pending && !items[0].releasing } else { items.is_empty() };
            t.check(&format!("recovery: releasing={releasing} was_on={was_on} now_on={now_on} → {}", if keep { "kept" } else { "removed" }), ok, items.len());
        }
        let _ = ManagedConfig::default().save();
    }
    let _ = run.delete_value(name);
    let _ = approved::write(&aref, None);
    t.check("cleanup", run.get_value::<String, _>(name).is_err() && approved::read(&aref).is_none(), "");
}
