//! Management window (egui), its own short-lived process: `logonloom --ui`.

use std::sync::mpsc::{channel, Receiver};

use eframe::egui::{self, Color32, RichText};

use crate::changes::{self, Action, Status};
use crate::core::{self, paths, t, AppConfig};
use crate::inventory::{FileState, Health, NativeState, ScanResult, SourceKind, StartupEntry, Tier};
use crate::orchestrate::{self, Condition, Group, ItemState, ManagedConfig, ManagedItem, RunSummary, Target, TargetKind};
use crate::takeover;
use crate::tf;

pub fn run() {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_title("LogonLoom").with_inner_size([1180.0, 760.0]).with_min_inner_size([760.0, 420.0]),
        ..Default::default()
    };
    if let Err(e) = eframe::run_native("LogonLoom", opts, Box::new(|cc| Ok(Box::new(App::new(&cc.egui_ctx))))) {
        core::log(format!("ui failed: {e}"));
    }
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let dir = core::windows_dir().join("Fonts");
    for (name, file) in [("cjk", "msyh.ttc"), ("cjk2", "simsun.ttc")] {
        if let Ok(bytes) = std::fs::read(dir.join(file)) {
            fonts.font_data.insert(name.into(), std::sync::Arc::new(egui::FontData::from_owned(bytes)));
            for fam in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                fonts.families.entry(fam).or_default().push(name.into());
            }
            break;
        }
    }
    ctx.set_fonts(fonts);
}

#[derive(PartialEq, Clone, Copy)]
enum Tab { Inventory, Managed, Timeline, History, Settings }

struct Editor {
    item: ManagedItem,
    is_new: bool,
    deps: String,
    wait_for: String,
    ready_when: String,
    errors: Vec<String>,
}

struct TakeDialog {
    entry: StartupEntry,
    group: Group,
    delay: u32,
}

struct App {
    tab: Tab,
    cfg: AppConfig,
    managed: ManagedConfig,
    scan: Option<ScanResult>,
    scan_rx: Option<Receiver<ScanResult>>,
    filter: String,
    status: String,
    editor: Option<Editor>,
    take: Option<TakeDialog>,
    runs: Vec<RunSummary>,
    run_idx: usize,
    history: Vec<changes::Record>,
    task_installed: bool,
    task_problem: Option<String>,
}

impl App {
    fn new(ctx: &egui::Context) -> Self {
        install_fonts(ctx);
        let cfg = AppConfig::load();
        core::set_english(cfg.english);
        let mut a = App {
            tab: Tab::Inventory, cfg, managed: ManagedConfig::load(), scan: None, scan_rx: None, filter: String::new(), status: String::new(),
            editor: None, take: None, runs: vec![], run_idx: 0, history: vec![], task_installed: false, task_problem: None,
        };
        a.refresh_all(ctx, false);
        a
    }

    fn refresh_all(&mut self, ctx: &egui::Context, verify: bool) {
        self.managed = ManagedConfig::load();
        self.runs = orchestrate::recent_runs(30);
        self.run_idx = self.run_idx.min(self.runs.len().saturating_sub(1));
        self.history = changes::history();
        self.task_installed = takeover::self_task_installed();
        self.task_problem = takeover::self_task_problem();
        self.start_scan(ctx, verify);
    }

    fn start_scan(&mut self, ctx: &egui::Context, verify: bool) {
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            crate::tasks::com_init();
            let r = crate::scan_now(verify);
            let _ = tx.send(r);
            ctx.request_repaint();
        });
        self.scan_rx = Some(rx);
    }

    fn after_change(&mut self, ctx: &egui::Context, msg: String) {
        self.status = msg;
        self.refresh_all(ctx, false);
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if let Some(rx) = &self.scan_rx {
            if let Ok(r) = rx.try_recv() {
                self.scan = Some(r);
                self.scan_rx = None;
            }
        }
        egui::Panel::top("tabs").show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.heading("LogonLoom");
                ui.add_space(12.0);
                for (tab, label) in [
                    (Tab::Inventory, t("全部自启项", "Inventory")),
                    (Tab::Managed, t("启动编排", "Orchestration")),
                    (Tab::Timeline, t("启动时间线", "Timeline")),
                    (Tab::History, t("修改记录", "History")),
                    (Tab::Settings, t("设置", "Settings")),
                ] {
                    ui.selectable_value(&mut self.tab, tab, label);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button(t("刷新", "Refresh")).clicked() {
                        self.refresh_all(&ctx, false);
                    }
                    if self.scan_rx.is_some() {
                        ui.spinner();
                    }
                });
            });
            if !self.task_installed || self.task_problem.is_some() {
                let msg = self.task_problem.clone().unwrap_or_else(|| t("「登录时启动 LogonLoom」还没打开：启动编排里的程序开机不会被启动。去「设置」打开。", "LogonLoom does not start at logon yet; managed items will not start. Turn it on in Settings.").into());
                ui.colored_label(Color32::from_rgb(200, 120, 0), msg);
            }
            ui.add_space(2.0);
        });
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(&self.status);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(s) = &self.scan {
                        ui.weak(tf!("{} 项 · 扫描 {} ms", "{} entries · scan {} ms", s.entries.len(), s.took_ms));
                    }
                });
            });
        });
        egui::CentralPanel::default().show(ui, |ui| match self.tab {
            Tab::Inventory => self.inventory(ui, &ctx),
            Tab::Managed => self.managed_tab(ui, &ctx),
            Tab::Timeline => self.timeline(ui),
            Tab::History => self.history_tab(ui, &ctx),
            Tab::Settings => self.settings(ui, &ctx),
        });
        self.editor_window(&ctx);
        self.take_window(&ctx);
    }
}

fn health_badge(ui: &mut egui::Ui, e: &StartupEntry) {
    let (sym, col) = match e.health {
        Health::Ok => ("", Color32::GRAY),
        Health::Info => ("ⓘ", Color32::from_rgb(90, 140, 200)),
        Health::Warning => ("⚠", Color32::from_rgb(210, 140, 0)),
        Health::Error => ("⛔", Color32::from_rgb(210, 60, 60)),
    };
    if sym.is_empty() {
        ui.label("");
    } else {
        ui.label(RichText::new(sym).color(col)).on_hover_text(&e.health_note);
    }
}

fn open_location(e: &StartupEntry) {
    use std::os::windows::process::CommandExt;
    let target = match e.kind {
        SourceKind::StartupFolder => Some(e.location.clone()),
        _ => e.exe.clone().filter(|x| std::path::Path::new(x).exists()),
    };
    if let Some(p) = target {
        let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{p}\"")).spawn();
    }
}

impl App {
    // ------------------------------------------------------------ inventory

    fn inventory(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            ui.label(t("筛选", "Filter"));
            ui.add(egui::TextEdit::singleline(&mut self.filter).desired_width(240.0));
            if ui.checkbox(&mut self.cfg.show_windows_items, t("显示 Windows 自带项", "Show Windows items")).changed() {
                let _ = self.cfg.save();
            }
            if ui.button(t("校验数字签名", "Verify signatures")).on_hover_text(t("会慢一些", "slower")).clicked() {
                self.start_scan(ctx, true);
            }
        });
        if let Some(s) = &self.scan {
            for e in &s.errors {
                ui.colored_label(Color32::RED, e);
            }
        }
        ui.separator();
        let Some(scan) = self.scan.as_ref() else {
            ui.spinner();
            return;
        };
        let f = self.filter.to_lowercase();
        let mut action: Option<(String, &'static str)> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for tier in [Tier::Mine, Tier::ThirdParty, Tier::Windows] {
                if tier == Tier::Windows && !self.cfg.show_windows_items {
                    continue;
                }
                let list: Vec<&StartupEntry> = scan.entries.iter().filter(|e| e.tier == tier).filter(|e| {
                    f.is_empty() || e.name.to_lowercase().contains(&f) || e.raw_command.to_lowercase().contains(&f) || e.publisher.to_lowercase().contains(&f) || e.source_label.to_lowercase().contains(&f)
                }).collect();
                let title = match tier {
                    Tier::Mine => t("我的", "Mine"),
                    Tier::ThirdParty => t("第三方", "Third-party"),
                    Tier::Windows => t("Windows 自带（只看）", "Windows (read-only)"),
                };
                if list.is_empty() {
                    continue;
                }
                egui::CollapsingHeader::new(format!("{title}（{}）", list.len())).id_salt(title).default_open(tier != Tier::Windows).show(ui, |ui| {
                    egui::Grid::new(format!("grid{tier:?}")).striped(true).num_columns(7).min_col_width(20.0).show(ui, |ui| {
                        ui.strong(t("开", "On"));
                        ui.strong("");
                        ui.strong("");
                        ui.strong(t("名称", "Name"));
                        ui.strong(t("来源", "Source"));
                        ui.strong(t("发布者", "Publisher"));
                        ui.strong(t("命令 / 说明", "Command / details"));
                        ui.end_row();
                        for e in list {
                            let mut on = e.state != NativeState::Disabled;
                            let cb = ui.add_enabled(e.can_toggle && !e.managed, egui::Checkbox::without_text(&mut on));
                            let cb = if !e.can_toggle { cb.on_disabled_hover_text(&e.toggle_block) } else if e.managed { cb.on_disabled_hover_text(t("由 LogonLoom 编排启动，在「启动编排」里管理", "managed in Orchestration")) } else { cb };
                            if cb.changed() {
                                action = Some((e.id.clone(), if on { "enable" } else { "disable" }));
                            }
                            health_badge(ui, e);
                            if let Some(a) = entry_menu(ui, e, self.cfg.is_mine(&e.id)) {
                                action = Some((e.id.clone(), a));
                            }
                            let mut name = RichText::new(&e.name);
                            if e.managed {
                                name = name.color(Color32::from_rgb(60, 150, 90));
                            }
                            if e.file == FileState::Missing {
                                name = name.strikethrough();
                            }
                            ui.label(name).on_hover_text(&e.id);
                            ui.label(&e.source_label).on_hover_text(&e.location);
                            ui.label(format!("{}{}", e.publisher, if e.signature.is_empty() { String::new() } else { format!(" · {}", e.signature) }));
                            let cmd: String = e.raw_command.chars().take(70).collect();
                            let detail = if e.extra.is_empty() { e.raw_command.clone() } else { format!("{}\n{}", e.raw_command, e.extra) };
                            ui.label(RichText::new(if e.extra.is_empty() { cmd } else { format!("{cmd}  ·  {}", e.extra.chars().take(70).collect::<String>()) }).small()).on_hover_text(detail);
                            ui.end_row();
                        }
                    });
                });
            }
        });
        if let Some((id, what)) = action {
            let Some(e) = self.scan.as_ref().and_then(|s| s.entries.iter().find(|x| x.id == id)).cloned() else { return };
            match what {
                "enable" | "disable" => {
                    let en = what == "enable";
                    let r = changes::set_enabled(&e, en, if en { Action::Enable } else { Action::Disable }, None, "");
                    let msg = match r {
                        Ok(_) => tf!("已{}「{}」，可在「修改记录」撤销", "{} '{}' (undo in History)", if en { t("启用", "Enabled") } else { t("停用", "Disabled") }, e.name),
                        Err(err) => tf!("没有改动「{}」：{}", "'{}' not changed: {}", e.name, err),
                    };
                    self.after_change(ctx, msg);
                }
                "mine" => {
                    if self.cfg.is_mine(&e.id) {
                        self.cfg.mine_ids.retain(|x| x != &e.id);
                    } else {
                        self.cfg.mine_ids.push(e.id.clone());
                    }
                    let _ = self.cfg.save();
                    self.start_scan(ctx, false);
                }
                "take" => self.take = Some(TakeDialog { entry: e, group: Group::Medium, delay: 0 }),
                _ => {}
            }
        }
    }

    fn take_window(&mut self, ctx: &egui::Context) {
        let Some(d) = self.take.as_mut() else { return };
        let mut open = true;
        let mut go = false;
        egui::Window::new(t("交给 LogonLoom 启动", "Take over")).open(&mut open).collapsible(false).resizable(false).show(ctx, |ui| {
            ui.label(RichText::new(&d.entry.name).strong());
            ui.label(RichText::new(&d.entry.raw_command).small());
            ui.add_space(6.0);
            ui.label(t("Windows 里原来的自启项会保留，只是被关掉；以后「释放」可以原样恢复。", "The original entry is kept but switched off; Release restores it exactly."));
            ui.horizontal(|ui| {
                ui.label(t("分组", "Group"));
                egui::ComboBox::from_id_salt("tg").selected_text(d.group.label()).show_ui(ui, |ui| {
                    for g in Group::ALL {
                        ui.selectable_value(&mut d.group, g, g.label());
                    }
                });
                ui.label(t("登录后延迟（秒）", "Delay after logon (s)"));
                ui.add(egui::DragValue::new(&mut d.delay).range(0..=3600));
            });
            if ui.button(t("接管", "Take over")).clicked() {
                go = true;
            }
        });
        if go {
            let d = self.take.take().unwrap();
            let mut m = ManagedConfig::load();
            let msg = match takeover::take(&d.entry, &mut m, d.group, d.delay) {
                Ok(it) => tf!("「{}」已交给 LogonLoom，下次登录由它启动", "'{}' is now started by LogonLoom", it.name),
                Err(e) => tf!("没有接管：{}", "Not taken over: {}", e),
            };
            self.after_change(ctx, msg);
        } else if !open {
            self.take = None;
        }
    }

    // ------------------------------------------------------------ orchestration

    fn managed_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.horizontal(|ui| {
            if ui.button(t("＋ 添加程序", "+ Add program")).clicked() {
                let it = ManagedItem::new("", Target { kind: TargetKind::Exe, path: String::new(), args: String::new(), work_dir: String::new(), ps_bypass: false, use_pwsh: false });
                self.editor = Some(Editor { item: it, is_new: true, deps: String::new(), wait_for: String::new(), ready_when: String::new(), errors: vec![] });
            }
            if ui.button(t("▶ 立即按编排启动", "▶ Launch now")).on_hover_text(t("已在运行的会跳过", "running ones are skipped")).clicked() {
                use std::os::windows::process::CommandExt;
                let _ = std::process::Command::new(paths::exe()).arg("--launch-managed").creation_flags(0x0800_0000).spawn();
                self.status = t("已开始启动，稍后在「启动时间线」查看结果", "Launching; see Timeline for results").into();
            }
            ui.label(t("同时启动上限", "Max parallel"));
            if ui.add(egui::DragValue::new(&mut self.managed.max_concurrency).range(1..=16)).changed() {
                let _ = self.managed.save();
            }
            ui.label(t("「延后」组额外等待（秒）", "Delayed group wait (s)"));
            let mut dl = *self.managed.group_delays.get(&Group::Delayed).unwrap_or(&30);
            if ui.add(egui::DragValue::new(&mut dl).range(0..=600)).changed() {
                self.managed.group_delays.insert(Group::Delayed, dl);
                let _ = self.managed.save();
            }
        });
        for e in self.managed.validate() {
            ui.colored_label(Color32::RED, e);
        }
        ui.separator();
        let last: Option<&RunSummary> = self.runs.first();
        let mut edit: Option<String> = None;
        let mut release: Option<String> = None;
        let mut toggle: Option<String> = None;
        let mut moves: Option<(String, i32)> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for g in Group::ALL {
                let mut items: Vec<&ManagedItem> = self.managed.items.iter().filter(|i| i.group == g).collect();
                items.sort_by_key(|i| i.order);
                if items.is_empty() {
                    continue;
                }
                let gd = self.managed.group_delays.get(&g).copied().unwrap_or(0);
                ui.label(RichText::new(format!("{}{}", g.label(), if gd > 0 { tf!("（+{} 秒）", " (+{}s)", gd) } else { String::new() })).strong());
                egui::Grid::new(format!("m{g:?}")).striped(true).num_columns(7).show(ui, |ui| {
                    for it in items {
                        let mut en = it.enabled;
                        if ui.checkbox(&mut en, "").changed() {
                            toggle = Some(it.id.clone());
                        }
                        ui.label(RichText::new(&it.name).strong()).on_hover_text(&it.target.path);
                        let mut desc = vec![];
                        if it.delay_seconds > 0 {
                            desc.push(tf!("+{} 秒", "+{}s", it.delay_seconds));
                        }
                        if !it.depends_on.is_empty() {
                            let names: Vec<String> = it.depends_on.iter().map(|d| self.managed.resolve(d).map(|x| x.name.clone()).unwrap_or(d.clone())).collect();
                            desc.push(tf!("等 {}", "after {}", names.join("、")));
                        }
                        for c in &it.wait_for {
                            desc.push(tf!("先等 {}", "wait {}", c));
                        }
                        for c in &it.ready_when {
                            desc.push(tf!("就绪：{}", "ready: {}", c));
                        }
                        ui.label(RichText::new(desc.join(" · ")).small());
                        ui.label(RichText::new(it.origin.as_ref().map(|o| o.source.clone()).unwrap_or_else(|| t("自定义", "custom").into())).small());
                        match last.and_then(|r| r.last.get(&it.id)) {
                            Some(s) => {
                                let col = if s.is_bad() { Color32::from_rgb(210, 60, 60) } else { Color32::from_rgb(60, 150, 90) };
                                ui.label(RichText::new(s.label()).color(col).small());
                            }
                            None => {
                                ui.label("");
                            }
                        }
                        ui.horizontal(|ui| {
                            if ui.small_button("↑").clicked() {
                                moves = Some((it.id.clone(), -1));
                            }
                            if ui.small_button("↓").clicked() {
                                moves = Some((it.id.clone(), 1));
                            }
                            if ui.small_button(t("编辑", "Edit")).clicked() {
                                edit = Some(it.id.clone());
                            }
                            let rl = if it.origin.is_some() { t("释放", "Release") } else { t("删除", "Remove") };
                            if ui.small_button(rl).on_hover_text(t("交还给 Windows，原样恢复", "hand back to Windows as it was")).clicked() {
                                release = Some(it.id.clone());
                            }
                        });
                        ui.end_row();
                    }
                });
                ui.add_space(8.0);
            }
            if self.managed.items.is_empty() {
                ui.label(t("还没有程序。在「全部自启项」里点 ⋯ →「交给 LogonLoom 启动」，或点「添加程序」。", "Nothing yet. Use ⋯ → Take over in Inventory, or Add program."));
            }
        });
        if let Some(id) = toggle {
            if let Some(i) = self.managed.items.iter_mut().find(|i| i.id == id) {
                i.enabled = !i.enabled;
            }
            let _ = self.managed.save();
        }
        if let Some((id, dir)) = moves {
            let g = self.managed.items.iter().find(|i| i.id == id).map(|i| i.group);
            if let Some(g) = g {
                let mut ids: Vec<(i32, String)> = self.managed.items.iter().filter(|i| i.group == g).map(|i| (i.order, i.id.clone())).collect();
                ids.sort();
                if let Some(pos) = ids.iter().position(|x| x.1 == id) {
                    let np = pos as i32 + dir;
                    if np >= 0 && (np as usize) < ids.len() {
                        ids.swap(pos, np as usize);
                    }
                }
                for (n, (_, iid)) in ids.iter().enumerate() {
                    if let Some(i) = self.managed.items.iter_mut().find(|i| &i.id == iid) {
                        i.order = n as i32;
                    }
                }
                let _ = self.managed.save();
            }
        }
        if let Some(id) = edit {
            if let Some(it) = self.managed.items.iter().find(|i| i.id == id).cloned() {
                let deps = it.depends_on.iter().map(|d| self.managed.resolve(d).map(|x| x.name.clone()).unwrap_or(d.clone())).collect::<Vec<_>>().join(", ");
                self.editor = Some(Editor { wait_for: Condition::to_lines(&it.wait_for), ready_when: Condition::to_lines(&it.ready_when), deps, item: it, is_new: false, errors: vec![] });
            }
        }
        if let Some(id) = release {
            let mut m = ManagedConfig::load();
            let msg = match takeover::release(&id, &mut m) {
                Ok(s) => s,
                Err(e) => e,
            };
            self.after_change(ctx, msg);
        }
    }

    fn editor_window(&mut self, ctx: &egui::Context) {
        let Some(ed) = self.editor.as_mut() else { return };
        let mut open = true;
        let mut save = false;
        let title = if ed.is_new { t("添加程序", "Add program") } else { t("编辑", "Edit") };
        egui::Window::new(title).open(&mut open).collapsible(false).default_width(620.0).show(ctx, |ui| {
            egui::Grid::new("ed").num_columns(2).spacing([10.0, 6.0]).show(ui, |ui| {
                let it = &mut ed.item;
                ui.label(t("名称", "Name"));
                ui.text_edit_singleline(&mut it.name);
                ui.end_row();
                ui.label(t("类型", "Kind"));
                egui::ComboBox::from_id_salt("kind").selected_text(format!("{:?}", it.target.kind)).show_ui(ui, |ui| {
                    ui.selectable_value(&mut it.target.kind, TargetKind::Exe, t("程序 (.exe)", "Program (.exe)"));
                    ui.selectable_value(&mut it.target.kind, TargetKind::Shortcut, t("快捷方式 (.lnk)", "Shortcut (.lnk)"));
                    ui.selectable_value(&mut it.target.kind, TargetKind::Script, t("脚本 (.ps1/.cmd/.vbs)，无窗口", "Script, hidden"));
                    ui.selectable_value(&mut it.target.kind, TargetKind::Task, t("计划任务（适合要管理员权限的程序）", "Scheduled task (for elevated programs)"));
                });
                ui.end_row();
                ui.label(if it.target.kind == TargetKind::Task { t("任务路径", "Task path") } else { t("路径", "Path") });
                ui.add(egui::TextEdit::singleline(&mut it.target.path).desired_width(460.0));
                ui.end_row();
                if it.target.kind != TargetKind::Task {
                    ui.label(t("参数", "Arguments"));
                    ui.add(egui::TextEdit::singleline(&mut it.target.args).desired_width(460.0));
                    ui.end_row();
                    ui.label(t("工作目录", "Working dir"));
                    ui.add(egui::TextEdit::singleline(&mut it.target.work_dir).desired_width(460.0));
                    ui.end_row();
                }
                if it.target.kind == TargetKind::Script {
                    ui.label("PowerShell");
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut it.target.ps_bypass, "-ExecutionPolicy Bypass");
                        ui.checkbox(&mut it.target.use_pwsh, t("用 pwsh 7", "use pwsh 7"));
                    });
                    ui.end_row();
                }
                ui.label(t("分组 / 延迟", "Group / delay"));
                ui.horizontal(|ui| {
                    egui::ComboBox::from_id_salt("grp").selected_text(it.group.label()).show_ui(ui, |ui| {
                        for g in Group::ALL {
                            ui.selectable_value(&mut it.group, g, g.label());
                        }
                    });
                    ui.label(t("登录后", "after logon"));
                    ui.add(egui::DragValue::new(&mut it.delay_seconds).range(0..=3600).suffix(" s"));
                    ui.label(t("超时", "timeout"));
                    ui.add(egui::DragValue::new(&mut it.timeout_seconds).range(1..=3600).suffix(" s"));
                });
                ui.end_row();
                ui.label(t("依赖（名字，逗号分隔）", "Depends on (names)"));
                ui.add(egui::TextEdit::singleline(&mut ed.deps).desired_width(460.0));
                ui.end_row();
                ui.label(t("启动前先等", "Wait before start"));
                ui.add(egui::TextEdit::multiline(&mut ed.wait_for).desired_rows(2).desired_width(460.0).hint_text("tcp 127.0.0.1:7897"));
                ui.end_row();
                ui.label(t("启动后算就绪", "Ready when"));
                ui.add(egui::TextEdit::multiline(&mut ed.ready_when).desired_rows(2).desired_width(460.0).hint_text("url https://www.gstatic.com/generate_204 proxy=http://127.0.0.1:7897 expect=204"));
                ui.end_row();
                let it = &mut ed.item;
                ui.label(t("已在运行时", "If running"));
                ui.horizontal(|ui| {
                    ui.checkbox(&mut it.skip_if_running, t("跳过", "skip"));
                    ui.label(t("按进程判断", "match"));
                    ui.add(egui::TextEdit::singleline(&mut it.running_match).desired_width(220.0).hint_text(t("默认：程序路径", "default: program path")));
                });
                ui.end_row();
                if it.origin.is_some() {
                    ui.label(t("防反弹", "Reclaim"));
                    ui.checkbox(&mut it.auto_reclaim, t("程序自己又打开 Windows 自启时，自动关掉（每分钟最多 3 次）", "switch the Windows entry off again if the program re-enables it (max 3/min)"));
                    ui.end_row();
                }
                ui.label(t("备注", "Notes"));
                ui.add(egui::TextEdit::singleline(&mut it.notes).desired_width(460.0));
                ui.end_row();
            });
            ui.weak(t("条件写法：process 名字或路径 · tcp 主机:端口 [x次数] · url 网址 [proxy=http://…|socks5://…] [expect=204]", "Conditions: process <name|path> · tcp host:port [xN] · url <url> [proxy=…] [expect=…]"));
            for e in &ed.errors {
                ui.colored_label(Color32::RED, e);
            }
            if ui.button(t("保存", "Save")).clicked() {
                save = true;
            }
        });
        if save {
            let ed = self.editor.as_mut().unwrap();
            let (w, mut errs) = Condition::parse_lines(&ed.wait_for);
            let (r, e2) = Condition::parse_lines(&ed.ready_when);
            errs.extend(e2);
            let mut m = ManagedConfig::load();
            let deps: Vec<String> = ed.deps.split([',', '，', '、']).map(str::trim).filter(|s| !s.is_empty()).map(|d| m.resolve(d).map(|x| x.id.clone()).unwrap_or(d.to_string())).collect();
            ed.item.wait_for = w;
            ed.item.ready_when = r;
            ed.item.depends_on = deps;
            if ed.item.name.trim().is_empty() {
                errs.push(t("请填名称", "Name is required").into());
            }
            if errs.is_empty() {
                match m.items.iter_mut().find(|i| i.id == ed.item.id) {
                    Some(x) => *x = ed.item.clone(),
                    None => {
                        ed.item.order = m.items.len() as i32;
                        m.items.push(ed.item.clone());
                    }
                }
                errs = m.validate();
                if errs.is_empty() {
                    match m.save() {
                        Ok(()) => {
                            self.editor = None;
                            self.managed = m;
                            self.status = t("已保存", "Saved").into();
                            return;
                        }
                        Err(e) => errs.push(e),
                    }
                }
            }
            self.editor.as_mut().unwrap().errors = errs;
        } else if !open {
            self.editor = None;
        }
    }

    // ------------------------------------------------------------ timeline

    fn timeline(&mut self, ui: &mut egui::Ui) {
        if self.runs.is_empty() {
            ui.label(t("还没有启动记录。", "No runs yet."));
            return;
        }
        let label = |r: &RunSummary| {
            format!("{} · {}", r.base_at.map(|b| b.format("%m-%d %H:%M:%S").to_string()).unwrap_or_default(), if r.base_kind == "logon" { t("登录", "logon") } else { t("手动", "manual") })
        };
        ui.horizontal(|ui| {
            ui.label(t("哪一次", "Run"));
            egui::ComboBox::from_id_salt("run").selected_text(label(&self.runs[self.run_idx])).show_ui(ui, |ui| {
                for (i, r) in self.runs.iter().enumerate() {
                    ui.selectable_value(&mut self.run_idx, i, label(r));
                }
            });
        });
        let r = &self.runs[self.run_idx];
        if let (Some(b), Some(m)) = (r.base_at, r.manager_started_at) {
            if r.base_kind == "logon" {
                ui.label(tf!("登录 {} → LogonLoom 启动用了 {:.1} 秒", "Logon {} → LogonLoom started after {:.1}s", b.format("%H:%M:%S"), (m - b).num_milliseconds() as f64 / 1000.0));
            }
        }
        ui.separator();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("tl").striped(true).num_columns(4).show(ui, |ui| {
                ui.strong(t("登录后", "Offset"));
                ui.strong(t("程序", "Item"));
                ui.strong(t("状态", "State"));
                ui.strong(t("说明", "Detail"));
                ui.end_row();
                for e in &r.events {
                    ui.monospace(format!("+{:.2}s", e.offset));
                    ui.label(&e.item_name);
                    let col = if e.state.is_bad() { Color32::from_rgb(210, 60, 60) } else if matches!(e.state, ItemState::Started | ItemState::Ready) { Color32::from_rgb(60, 150, 90) } else { ui.visuals().text_color() };
                    ui.label(RichText::new(e.state.label()).color(col));
                    ui.label(format!("{}{}", e.detail, e.pid.map(|p| format!(" (pid {p})")).unwrap_or_default()));
                    ui.end_row();
                }
            });
        });
    }

    // ------------------------------------------------------------ history

    fn history_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut undo: Option<String> = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("hist").striped(true).num_columns(6).show(ui, |ui| {
                ui.strong(t("时间", "Time"));
                ui.strong(t("项目", "Entry"));
                ui.strong(t("操作", "Action"));
                ui.strong(t("结果", "Result"));
                ui.strong(t("前 → 后", "Before → after"));
                ui.strong("");
                ui.end_row();
                for r in &self.history {
                    ui.label(r.at.format("%m-%d %H:%M:%S").to_string());
                    ui.label(&r.entry_name).on_hover_text(&r.entry_id);
                    ui.label(match r.action {
                        Action::Disable => t("停用", "disable"),
                        Action::Enable => t("启用", "enable"),
                        Action::TakeOver => t("接管", "take over"),
                        Action::Release => t("释放", "release"),
                        Action::AutoReclaim => t("自动收回", "auto-reclaim"),
                        Action::Undo => t("撤销", "undo"),
                    });
                    ui.label(match r.status {
                        Status::Completed => t("完成", "done"),
                        Status::Pending => t("未完成", "pending"),
                        Status::Failed => t("失败", "failed"),
                        Status::Undone => t("已撤销", "undone"),
                        Status::Conflict => t("冲突", "conflict"),
                    }).on_hover_text(&r.error);
                    ui.label(RichText::new(format!("{} → {}", r.before.describe(), r.after.describe())).small());
                    if r.status == Status::Completed && matches!(r.action, Action::Disable | Action::Enable | Action::AutoReclaim) {
                        if ui.small_button(t("撤销", "Undo")).clicked() {
                            undo = Some(r.op_id.clone());
                        }
                    } else {
                        ui.label("");
                    }
                    ui.end_row();
                }
            });
        });
        if let Some(op) = undo {
            let msg = match changes::undo(&op) {
                Ok(s) | Err(s) => s,
            };
            self.after_change(ctx, msg);
        }
    }

    // ------------------------------------------------------------ settings

    fn settings(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut on = self.task_installed;
        if ui.checkbox(&mut on, t("登录时启动 LogonLoom（普通权限、无延迟的登录计划任务）", "Start LogonLoom at logon (normal-privilege logon task, no delay)")).changed() {
            let r = if on { takeover::install_self_task() } else { takeover::uninstall_self_task() };
            let msg = match r {
                Ok(()) => if on { t("已创建登录任务", "Logon task created") } else { t("已删除登录任务", "Logon task removed") }.to_string(),
                Err(e) => e,
            };
            self.after_change(ctx, msg);
        }
        if let Some(p) = &self.task_problem {
            ui.colored_label(Color32::from_rgb(200, 120, 0), p);
            if ui.button(t("修复（重新创建任务）", "Repair")).clicked() {
                let msg = takeover::install_self_task().map(|_| t("已修复", "Repaired").to_string()).unwrap_or_else(|e| e);
                self.after_change(ctx, msg);
            }
        }
        if ui.checkbox(&mut self.cfg.notify_new_entries, t("出现新的自启项时通知我", "Notify me about new autostart entries")).changed() {
            let _ = self.cfg.save();
        }
        if ui.checkbox(&mut self.cfg.english, "English UI").changed() {
            let _ = self.cfg.save();
            core::set_english(self.cfg.english);
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.label(tf!("数据目录：{}", "Data folder: {}", paths::root().display()));
            if ui.button(t("打开", "Open")).clicked() {
                let _ = std::process::Command::new("explorer.exe").arg(paths::root()).spawn();
            }
        });
        ui.label(tf!("程序：{}", "Program: {}", paths::exe().display()));
        ui.add_space(12.0);
        ui.label(RichText::new(format!("LogonLoom {}", crate::VERSION)).strong());
        ui.label(t("参考并致谢：StartQueue、TidyWindow、Windows Startup App Manager、WinStart 等开源项目，详见 ACKNOWLEDGMENTS.md。", "Thanks to StartQueue, TidyWindow, Windows Startup App Manager, WinStart and others; see ACKNOWLEDGMENTS.md."));
    }
}

fn entry_menu(ui: &mut egui::Ui, e: &StartupEntry, mine: bool) -> Option<&'static str> {
    let mut out = None;
    ui.menu_button("⋯", |ui| {
        if e.can_take_over && !e.managed && ui.button(t("交给 LogonLoom 启动…", "Take over…")).clicked() {
            out = Some("take");
            ui.close();
        }
        if ui.button(if mine { t("取消「我的」标记", "Unmark as mine") } else { t("标记为「我的」", "Mark as mine") }).clicked() {
            out = Some("mine");
            ui.close();
        }
        if ui.button(t("打开所在位置", "Open location")).clicked() {
            open_location(e);
            ui.close();
        }
        if ui.button(t("复制命令", "Copy command")).clicked() {
            ui.ctx().copy_text(e.raw_command.clone());
            ui.close();
        }
    });
    out
}
