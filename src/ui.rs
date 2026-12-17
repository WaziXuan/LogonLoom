//! Management window (egui), its own short-lived process: `logonloom --ui`.
//!
//! Look: calm dark "Fluent" palette, left navigation, one table system, chips for states,
//! toasts with undo. Visual system from the design review in docs/UI.md.

use std::collections::HashSet;
use std::sync::mpsc::{channel, Receiver};

use eframe::egui::{self, vec2, Align, Align2, Color32, FontFamily, FontId, Frame, Id, Layout, Margin, Rect, RichText, Sense, Stroke, StrokeKind, UiBuilder};

use crate::changes::{self, Action, Status};
use crate::core::{self, paths, t, AppConfig};
use crate::inventory::{FileState, Health, NativeState, ScanResult, SourceKind, StartupEntry, Tier};
use crate::orchestrate::{self, Condition, Group, ItemState, ManagedConfig, ManagedItem, RunSummary, Target, TargetKind};
use crate::takeover;
use crate::tf;

/// What to do in the window once a background job is finished.
type Done = Box<dyn FnOnce(&mut App, &egui::Context) + Send>;

/// Work off the UI thread (Task Scheduler, registry writes, waiting for a run).
struct Job {
    label: String,
    /// Changes Windows or the configuration: one at a time.
    writes: bool,
    rx: Receiver<Done>,
}

/// The change in progress, so closing the window lets it finish instead of cutting it in half.
static WRITER: std::sync::Mutex<Option<std::thread::JoinHandle<()>>> = std::sync::Mutex::new(None);

/// Only one management window: a second `--ui` brings the first to the front instead.
fn single_instance() -> bool {
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE};
    let name = core::wide("Local\\LogonLoom.UI");
    unsafe {
        let Ok(m) = CreateMutexW(None, true, windows::core::PCWSTR(name.as_ptr())) else { return true };
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let title = core::wide("LogonLoom");
            if let Ok(h) = FindWindowW(windows::core::PCWSTR::null(), windows::core::PCWSTR(title.as_ptr())) {
                let _ = ShowWindow(h, SW_RESTORE);
                let _ = SetForegroundWindow(h);
            }
            return false;
        }
        let _keep = m; // HANDLE has no Drop: held until the process exits.
    }
    true
}

pub fn run(shot: Option<std::path::PathBuf>) {
    if shot.is_none() && !single_instance() {
        return;
    }
    let size = if shot.is_some() { [1280.0, 800.0] } else { [1180.0, 760.0] };
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_icon(egui::IconData { rgba: crate::icon::render(64, false), width: 64, height: 64 }).with_title("LogonLoom").with_inner_size(size).with_min_inner_size([860.0, 480.0]),
        ..Default::default()
    };
    if let Err(e) = eframe::run_native("LogonLoom", opts, Box::new(move |cc| Ok(Box::new(App::new(&cc.egui_ctx, shot))))) {
        core::log(format!("ui failed: {e}"));
    }
    let w = WRITER.lock().unwrap().take();
    if let Some(w) = w {
        let _ = w.join();
    }
}

// ================================================================ look

mod pal {
    use eframe::egui::Color32;
    pub const fn c(h: u32) -> Color32 {
        Color32::from_rgb((h >> 16) as u8, (h >> 8) as u8, h as u8)
    }
    pub const BG: Color32 = c(0x111317);
    pub const SIDEBAR: Color32 = c(0x15181E);
    pub const SURFACE: Color32 = c(0x191D24);
    pub const RAISED: Color32 = c(0x222732);
    pub const HOVER: Color32 = c(0x1C212A);
    pub const SELECTED: Color32 = c(0x1D2A3F);
    pub const BORDER: Color32 = c(0x262C38);
    pub const BORDER_STRONG: Color32 = c(0x394254);
    pub const TEXT: Color32 = c(0xECEFF4);
    pub const TEXT2: Color32 = c(0x9BA3B4);
    /// 4.5:1 or better on every surface except SELECTED (use TEXT2 there).
    pub const TEXT3: Color32 = c(0x808B9F);
    pub const ACCENT: Color32 = c(0x5EA2FF);
    pub const ACCENT_FILL: Color32 = c(0x2B6FD6);
    pub const SUCCESS: Color32 = c(0x34D399);
    pub const WARNING: Color32 = c(0xF5B749);
    pub const DANGER: Color32 = c(0xF87171);
}
use pal::*;

// Segoe Fluent Icons code points.
const I_LIST: char = '\u{E8FD}';
const I_FLOW: char = '\u{E8CB}';
const I_CLOCK: char = '\u{E823}';
const I_HISTORY: char = '\u{E81C}';
const I_SETTINGS: char = '\u{E713}';
const I_MORE: char = '\u{E712}';
const I_REFRESH: char = '\u{E72C}';
const I_WARN: char = '\u{E7BA}';
const I_CHEV_D: char = '\u{E70D}';
const I_CHEV_R: char = '\u{E76C}';
const I_COPY: char = '\u{E8C8}';
const I_CLOSE: char = '\u{E711}';
const I_SEARCH: char = '\u{E721}';
const I_PLAY: char = '\u{E768}';
const I_ADD: char = '\u{E710}';
const I_CHECK: char = '\u{E73E}';
const I_LOCK: char = '\u{E72E}';
const I_UP: char = '\u{E74A}';
const I_DOWN: char = '\u{E74B}';

#[derive(Clone, Copy, PartialEq)]
enum Tone { Blue, Green, Yellow, Red, Gray }

impl Tone {
    /// (background, border, text)
    fn colors(self) -> (Color32, Color32, Color32) {
        use pal::c;
        match self {
            Tone::Blue => (c(0x182942), c(0x284773), c(0x8AC0FF)),
            Tone::Green => (c(0x132B24), c(0x1E4D3E), c(0x6EE7B7)),
            Tone::Yellow => (c(0x2E2414), c(0x543F1D), c(0xFCD385)),
            Tone::Red => (c(0x32191D), c(0x5E2830), c(0xFCA5A5)),
            Tone::Gray => (c(0x222732), c(0x303746), c(0x9BA3B4)),
        }
    }
    fn solid(self) -> Color32 {
        match self {
            Tone::Blue => ACCENT,
            Tone::Green => SUCCESS,
            Tone::Yellow => WARNING,
            Tone::Red => DANGER,
            Tone::Gray => TEXT2,
        }
    }
}

fn semibold() -> FontFamily {
    FontFamily::Name("semibold".into())
}
fn icons() -> FontFamily {
    FontFamily::Name("icons".into())
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let dir = core::windows_dir().join("Fonts");
    let mut cache: std::collections::HashMap<&'static str, &'static [u8]> = Default::default();
    let mut reg = |fonts: &mut egui::FontDefinitions, key: &str, file: &'static str, index: u32| -> bool {
        let bytes = match cache.get(file) {
            Some(b) => *b,
            None => match std::fs::read(dir.join(file)) {
                // Leaked on purpose: the UI process is short-lived and the two YaHei faces share these bytes.
                Ok(b) => {
                    let b: &'static [u8] = Box::leak(b.into_boxed_slice());
                    cache.insert(file, b);
                    b
                }
                Err(_) => return false,
            },
        };
        let mut fd = egui::FontData::from_static(bytes);
        fd.index = index;
        if key == "consolas" {
            // Sits higher in its line than Segoe UI; level them, they share rows everywhere.
            fd.tweak.y_offset_factor = 0.12;
        }
        fonts.font_data.insert(key.into(), std::sync::Arc::new(fd));
        true
    };
    let mut prop = vec![];
    let mut mono = vec![];
    let mut bold = vec![];
    if reg(&mut fonts, "segoe", "segoeui.ttf", 0) {
        prop.push("segoe".to_string());
    }
    if reg(&mut fonts, "segoe_sb", "seguisb.ttf", 0) {
        bold.push("segoe_sb".to_string());
    }
    if reg(&mut fonts, "consolas", "consola.ttf", 0) {
        mono.push("consolas".to_string());
    }
    let cjk = if reg(&mut fonts, "yahei", "msyh.ttc", 1) { Some("yahei") } else if reg(&mut fonts, "yahei", "simsun.ttc", 0) { Some("yahei") } else { None };
    if let Some(k) = cjk {
        prop.push(k.into());
        mono.push(k.into());
    }
    if reg(&mut fonts, "yahei_b", "msyhbd.ttc", 1) {
        bold.push("yahei_b".into());
    } else if let Some(k) = cjk {
        bold.push(k.into());
    }
    let defaults = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    for (fam, mut first) in [(FontFamily::Proportional, prop), (FontFamily::Monospace, mono)] {
        let list = fonts.families.entry(fam).or_default();
        first.extend(list.drain(..));
        *list = first;
    }
    bold.extend(defaults);
    fonts.families.insert(semibold(), bold);
    if reg(&mut fonts, "fluent", "SegoeIcons.ttf", 0) || reg(&mut fonts, "fluent", "segmdl2.ttf", 0) {
        fonts.families.insert(icons(), vec!["fluent".into()]);
    } else {
        fonts.families.insert(icons(), fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default());
    }
    ctx.set_fonts(fonts);
}

fn apply_style(ctx: &egui::Context) {
    use egui::TextStyle as TS;
    ctx.set_theme(egui::Theme::Dark);
    ctx.style_mut_of(egui::Theme::Dark, |s| {
        s.text_styles = [
            (TS::Heading, FontId::new(20.0, semibold())),
            (TS::Body, FontId::new(13.0, FontFamily::Proportional)),
            (TS::Button, FontId::new(13.0, FontFamily::Proportional)),
            (TS::Small, FontId::new(11.0, FontFamily::Proportional)),
            (TS::Monospace, FontId::new(12.0, FontFamily::Monospace)),
        ]
        .into();
        s.spacing.item_spacing = vec2(8.0, 6.0);
        s.spacing.button_padding = vec2(10.0, 4.0);
        s.spacing.interact_size.y = 26.0;
        s.spacing.window_margin = Margin::same(16);
        s.spacing.menu_margin = Margin::same(6);
        let v = &mut s.visuals;
        v.dark_mode = true;
        v.panel_fill = BG;
        v.window_fill = SURFACE;
        v.window_stroke = Stroke::new(1.0, BORDER);
        v.window_corner_radius = 10.into();
        v.menu_corner_radius = 8.into();
        v.extreme_bg_color = pal::c(0x0D0F13);
        v.faint_bg_color = HOVER;
        v.code_bg_color = RAISED;
        v.hyperlink_color = ACCENT;
        v.warn_fg_color = WARNING;
        v.error_fg_color = DANGER;
        v.weak_text_color = Some(TEXT2);
        v.selection.bg_fill = ACCENT_FILL.gamma_multiply(0.6);
        v.selection.stroke = Stroke::new(1.0, ACCENT);
        v.striped = false;
        v.window_shadow = egui::epaint::Shadow { offset: [0, 10], blur: 28, spread: 0, color: Color32::from_black_alpha(120) };
        v.popup_shadow = egui::epaint::Shadow { offset: [0, 6], blur: 16, spread: 0, color: Color32::from_black_alpha(100) };
        let w = &mut v.widgets;
        let set = |x: &mut egui::style::WidgetVisuals, bg: Color32, stroke: Stroke, fg: Color32| {
            x.bg_fill = bg;
            x.weak_bg_fill = bg;
            x.bg_stroke = stroke;
            x.fg_stroke = Stroke::new(1.0, fg);
            x.corner_radius = 6.into();
            x.expansion = 0.0;
        };
        set(&mut w.noninteractive, SURFACE, Stroke::new(1.0, BORDER), TEXT);
        set(&mut w.inactive, RAISED, Stroke::new(1.0, BORDER), TEXT);
        set(&mut w.hovered, pal::c(0x2A3140), Stroke::new(1.0, BORDER_STRONG), TEXT);
        set(&mut w.active, pal::c(0x313949), Stroke::new(1.0, ACCENT), TEXT);
        set(&mut w.open, pal::c(0x2A3140), Stroke::new(1.0, BORDER_STRONG), TEXT);
    });
}

// ---------------------------------------------------------------- small widgets

fn txt(s: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(s).size(size).color(color)
}
fn sbt(s: impl Into<String>, size: f32, color: Color32) -> RichText {
    RichText::new(s).size(size).color(color).family(semibold())
}
fn ico(code: char, size: f32, color: Color32) -> RichText {
    RichText::new(code.to_string()).family(icons()).size(size).color(color)
}

/// Icon and text in one label or button.
fn ico_txt(code: char, text: &str, size: f32, family: FontFamily, color: Color32) -> egui::text::LayoutJob {
    let mut j = egui::text::LayoutJob::default();
    let f = |fam: FontFamily, s: f32| egui::TextFormat { font_id: FontId::new(s, fam), color, valign: Align::Center, ..Default::default() };
    j.append(&code.to_string(), 0.0, f(icons(), size - 1.0));
    j.append(text, 8.0, f(family, size));
    j
}

/// Draws a chip whose left edge is at `left_center`; returns its rect.
fn paint_chip(p: &egui::Painter, left_center: egui::Pos2, text: &str, tone: Tone) -> Rect {
    let (bg, border, fg) = tone.colors();
    let g = p.layout_no_wrap(text.to_owned(), FontId::new(11.0, semibold()), fg);
    let rect = Rect::from_min_size(left_center - vec2(0.0, 10.0), vec2(g.size().x + 16.0, 20.0));
    p.rect_filled(rect, 10, bg);
    p.rect_stroke(rect, 10, Stroke::new(1.0, border), StrokeKind::Inside);
    p.galley(rect.center() - g.size() / 2.0, g, fg);
    rect
}

fn chip_width(ui: &egui::Ui, text: &str) -> f32 {
    ui.painter().layout_no_wrap(text.to_owned(), FontId::new(11.0, semibold()), TEXT).size().x + 16.0
}

fn chip(ui: &mut egui::Ui, text: &str, tone: Tone) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(chip_width(ui, text), 20.0), Sense::hover());
    paint_chip(ui.painter(), rect.left_center(), text, tone);
    resp
}

/// A chip that reacts to hover and clicks (hand cursor, brighter border).
fn clickable_chip(ui: &mut egui::Ui, text: &str, tone: Tone) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(chip_width(ui, text), 20.0), Sense::click());
    paint_chip(ui.painter(), rect.left_center(), text, tone);
    if resp.hovered() {
        ui.painter().rect_stroke(rect, 10, Stroke::new(1.0, tone.solid()), StrokeKind::Inside);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Blue "managed by LogonLoom" badge shown instead of an on/off switch.
fn managed_badge(ui: &mut egui::Ui) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(36.0, 20.0), Sense::click());
    let p = ui.painter();
    p.rect_filled(rect, 10, if resp.hovered() { pal::c(0x22385A) } else { pal::c(0x182942) });
    p.rect_stroke(rect, 10, Stroke::new(1.0, pal::c(0x2E4A75)), StrokeKind::Inside);
    p.text(rect.center(), Align2::CENTER_CENTER, I_FLOW, FontId::new(11.0, icons()), ACCENT);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Filter pill with an optional coloured dot before the label.
fn dot_pill(ui: &mut egui::Ui, text: &str, selected: bool, dot: Option<Color32>) -> egui::Response {
    match dot {
        None => pill(ui, text, selected),
        Some(c) => {
            let r = pill(ui, &format!("   {text}"), selected);
            ui.painter().circle_filled(egui::pos2(r.rect.left() + 14.0, r.rect.center().y), 3.0, c);
            r
        }
    }
}

/// Independent on/off filter (check mark when on).
fn check_pill(ui: &mut egui::Ui, text: &str, on: bool) -> egui::Response {
    let r = pill(ui, &format!("     {text}"), on);
    let c = egui::pos2(r.rect.left() + 17.0, r.rect.center().y);
    if on {
        ui.painter().text(c, Align2::CENTER_CENTER, I_CHECK, FontId::new(11.0, icons()), ACCENT);
    } else {
        ui.painter().rect_stroke(Rect::from_center_size(c, vec2(10.0, 10.0)), 3, Stroke::new(1.0, TEXT3), StrokeKind::Inside);
    }
    r
}

/// Instead of a switch that cannot be used: shows on/off and a lock. Clicking it explains why.
fn locked_switch(ui: &mut egui::Ui, on: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(36.0, 20.0), Sense::click());
    let p = ui.painter();
    p.rect_filled(rect, 10, RAISED);
    p.rect_stroke(rect, 10, Stroke::new(1.0, if resp.hovered() { TEXT3 } else { BORDER_STRONG }), StrokeKind::Inside);
    p.circle_filled(egui::pos2(rect.left() + 10.0, rect.center().y), 3.5, if on { ACCENT } else { TEXT3 });
    p.text(egui::pos2(rect.right() - 11.0, rect.center().y), Align2::CENTER_CENTER, I_LOCK, FontId::new(10.0, icons()), TEXT2);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A filter pill (toggle-able chip).
fn pill(ui: &mut egui::Ui, text: &str, selected: bool) -> egui::Response {
    let g = ui.painter().layout_no_wrap(text.to_owned(), FontId::new(12.0, if selected { semibold() } else { FontFamily::Proportional }), if selected { TEXT } else { TEXT2 });
    let (rect, resp) = ui.allocate_exact_size(vec2(g.size().x + 24.0, 28.0), Sense::click());
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, 14, SELECTED);
        p.rect_stroke(rect, 14, Stroke::new(1.0, pal::c(0x2E4A75)), StrokeKind::Inside);
    } else {
        p.rect_filled(rect, 14, if resp.hovered() { RAISED } else { Color32::TRANSPARENT });
        p.rect_stroke(rect, 14, Stroke::new(1.0, BORDER), StrokeKind::Inside);
    }
    p.galley(rect.center() - g.size() / 2.0, g, TEXT);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Fluent-style on/off switch.
fn switch(ui: &mut egui::Ui, on: bool, enabled: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(36.0, 20.0), if enabled { Sense::click() } else { Sense::hover() });
    let k = ui.ctx().animate_bool_responsive(resp.id, on);
    let a = if enabled { 1.0 } else { 0.4 };
    let p = ui.painter();
    let track = if on { ACCENT_FILL } else { RAISED };
    p.rect_filled(rect, 10, track.gamma_multiply(a));
    if !on {
        p.rect_stroke(rect, 10, Stroke::new(1.0, BORDER_STRONG.gamma_multiply(a)), StrokeKind::Inside);
    }
    let x = egui::lerp(rect.left() + 10.0..=rect.right() - 10.0, k);
    let knob = if on { Color32::WHITE } else { TEXT2 };
    p.circle_filled(egui::pos2(x, rect.center().y), if resp.hovered() && enabled { 6.5 } else { 6.0 }, knob.gamma_multiply(a));
    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

fn icon_button(ui: &mut egui::Ui, code: char, tip: &str) -> egui::Response {
    let r = ui.add(egui::Button::new(ico(code, 13.0, TEXT2)).frame_when_inactive(false).min_size(vec2(26.0, 26.0)));
    if tip.is_empty() { r } else { r.on_hover_text(tip) }
}

fn primary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(egui::Button::new(sbt(text, 13.0, Color32::WHITE)).fill(ACCENT_FILL).stroke(Stroke::NONE).min_size(vec2(0.0, 30.0)))
}

fn button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(egui::Button::new(text).min_size(vec2(0.0, 30.0)))
}

fn ico_button(ui: &mut egui::Ui, code: char, text: &str) -> egui::Response {
    ui.add(egui::Button::new(ico_txt(code, text, 13.0, FontFamily::Proportional, TEXT)).min_size(vec2(0.0, 30.0)))
}

fn primary_ico_button(ui: &mut egui::Ui, code: char, text: &str) -> egui::Response {
    ui.add(egui::Button::new(ico_txt(code, text, 13.0, semibold(), Color32::WHITE)).fill(ACCENT_FILL).stroke(Stroke::NONE).min_size(vec2(0.0, 30.0)))
}

fn danger_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let (bg, border, fg) = Tone::Red.colors();
    ui.add(egui::Button::new(sbt(text, 13.0, fg)).fill(bg).stroke(Stroke::new(1.0, border)).min_size(vec2(0.0, 30.0)))
}

fn card() -> Frame {
    Frame::new().fill(SURFACE).stroke(Stroke::new(1.0, BORDER)).corner_radius(8)
}

fn page_header(ui: &mut egui::Ui, title: &str, sub: &str, right: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(sbt(title, 20.0, TEXT));
            if !sub.is_empty() {
                ui.label(txt(sub, 12.0, TEXT3));
            }
        });
        ui.with_layout(Layout::right_to_left(Align::Center), right);
    });
    ui.add_space(14.0);
}

fn section_title(ui: &mut egui::Ui, title: &str, sub: &str) {
    // One text layout, so both sizes share a baseline.
    let mut j = egui::text::LayoutJob::default();
    let f = |fam: FontFamily, s: f32, color: Color32| egui::TextFormat { font_id: FontId::new(s, fam), color, ..Default::default() };
    j.append(title, 0.0, f(semibold(), 14.0, TEXT));
    if !sub.is_empty() {
        j.append(sub, 10.0, f(FontFamily::Proportional, 12.0, TEXT3));
    }
    ui.label(j);
    ui.add_space(4.0);
}

/// Splits a row into columns; width 0 = flexible.
fn split(rect: Rect, widths: &[f32]) -> Vec<Rect> {
    let (gap, pad) = (12.0, 12.0);
    let fixed: f32 = widths.iter().filter(|w| **w > 0.0).sum();
    let flex_n = widths.iter().filter(|w| **w <= 0.0).count().max(1) as f32;
    let flex = ((rect.width() - 2.0 * pad - gap * (widths.len().saturating_sub(1)) as f32 - fixed) / flex_n).max(120.0);
    let mut x = rect.left() + pad;
    widths
        .iter()
        .map(|w| {
            let w = if *w > 0.0 { *w } else { flex };
            let r = Rect::from_min_size(egui::pos2(x, rect.top()), vec2(w, rect.height()));
            x += w + gap;
            r
        })
        .collect()
}

fn cell<R>(ui: &mut egui::Ui, rect: Rect, f: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let mut c = ui.new_child(UiBuilder::new().max_rect(rect).layout(Layout::left_to_right(Align::Center)));
    c.set_clip_rect(rect.intersect(ui.clip_rect()));
    f(&mut c)
}

fn header_row(ui: &mut egui::Ui, widths: &[f32], labels: &[&str]) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::hover());
    let p = ui.painter();
    for (r, l) in split(rect, widths).iter().zip(labels) {
        p.text(r.left_center(), Align2::LEFT_CENTER, *l, FontId::new(12.0, FontFamily::Proportional), TEXT3);
    }
    p.hline(rect.x_range(), rect.bottom() - 0.5, Stroke::new(1.0, BORDER));
}

fn short(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n).collect::<String>())
    }
}

fn state_tone(s: ItemState) -> Tone {
    match s {
        ItemState::Ready | ItemState::Started => Tone::Green,
        ItemState::AlreadyRunning | ItemState::Disabled | ItemState::Cancelled => Tone::Gray,
        ItemState::Launching => Tone::Blue,
        s if s.is_bad() => Tone::Red,
        _ => Tone::Yellow,
    }
}

fn entry_status(e: &StartupEntry) -> Option<(&'static str, Tone)> {
    if e.file == FileState::Missing {
        return Some((t("文件缺失", "missing file"), Tone::Red));
    }
    match e.health {
        Health::Error => Some((t("有错误", "error"), Tone::Red)),
        Health::Warning => Some((if e.ambiguous_path { t("路径未加引号", "unquoted path") } else { t("需注意", "attention") }, Tone::Yellow)),
        Health::Info => Some((if e.ambiguous_path { t("路径未加引号", "unquoted path") } else { t("提示", "note") }, Tone::Gray)),
        // A managed entry is off on purpose: LogonLoom starts it.
        Health::Ok if e.state == NativeState::Disabled && !e.managed => Some((t("已停用", "off"), Tone::Gray)),
        Health::Ok => None,
    }
}

fn is_problem(e: &StartupEntry) -> bool {
    e.file == FileState::Missing || matches!(e.health, Health::Warning | Health::Error)
}

fn group_title(g: Group) -> (&'static str, &'static str) {
    match g {
        Group::High => (t("高", "High"), t("最先启动", "starts first")),
        Group::Medium => (t("中", "Medium"), ""),
        Group::Low => (t("低", "Low"), ""),
        Group::Delayed => (t("延后", "Delayed"), t("其他程序之后再等一会儿", "after the others, plus a wait")),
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

// ================================================================ app state

#[derive(PartialEq, Clone, Copy)]
enum Tab { Inventory, Managed, Timeline, History, Settings }

#[derive(PartialEq, Clone, Copy)]
enum InvFilter { All, Problems, Managed }

struct Editor {
    item: ManagedItem,
    /// As it was when the editor opened: untouched switches keep whatever is on disk by now.
    orig: ManagedItem,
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

struct Confirm {
    title: String,
    body: String,
    button: String,
    item_id: String,
}

struct Toast {
    msg: String,
    tone: Tone,
    undo: Option<String>,
    until: f64,
}

struct App {
    tab: Tab,
    cfg: AppConfig,
    managed: ManagedConfig,
    scan: Option<ScanResult>,
    scan_rx: Option<Receiver<(ScanResult, bool, Option<String>)>>,
    filter: String,
    inv_filter: InvFilter,
    /// Independent of the filter pills, so "problems + no services" works.
    hide_services: bool,
    /// Orchestration card to scroll to and flash after a jump from the inventory.
    focus_item: Option<String>,
    /// That item's outline fades until this time.
    flash: Option<(String, f64)>,
    /// Signatures were verified at least once in this window.
    verified: bool,
    collapsed: HashSet<Tier>,
    selected: Option<String>,
    editor: Option<Editor>,
    take: Option<TakeDialog>,
    confirm: Option<Confirm>,
    toasts: Vec<Toast>,
    runs: Vec<RunSummary>,
    run_idx: usize,
    tl_sel: Option<String>,
    history: Vec<changes::Record>,
    hist_undoable: bool,
    hist_open: Option<String>,
    logo: Option<egui::TextureHandle>,
    /// False until the first scan has looked at the logon task: nothing is claimed about it before that.
    task_known: bool,
    task_installed: bool,
    task_problem: Option<String>,
    shot: Option<Shot>,
    jobs: Vec<Job>,
    /// The selection was moved by the keyboard: bring it into view.
    scroll_sel: bool,
    /// The running tray is another build (the exe was updated under it).
    tray_old: bool,
}

impl App {
    fn new(ctx: &egui::Context, shot: Option<std::path::PathBuf>) -> Self {
        install_fonts(ctx);
        apply_style(ctx);
        let cfg = AppConfig::load();
        core::set_english(cfg.english);
        let mut a = App {
            tab: Tab::Inventory,
            cfg,
            managed: ManagedConfig::load(),
            scan: None,
            scan_rx: None,
            filter: String::new(),
            inv_filter: InvFilter::All,
            hide_services: false,
            focus_item: None,
            flash: None,
            verified: false,
            collapsed: [Tier::Windows].into_iter().collect(),
            selected: None,
            editor: None,
            take: None,
            confirm: None,
            toasts: vec![],
            runs: vec![],
            run_idx: 0,
            tl_sel: None,
            history: vec![],
            hist_undoable: false,
            hist_open: None,
            logo: None,
            task_known: false,
            task_installed: false,
            task_problem: None,
            shot: shot.map(|dir| Shot { dir, idx: 0, frames: 0, waiting: false }),
            jobs: vec![],
            scroll_sel: false,
            tray_old: false,
        };
        a.refresh_all(ctx, false);
        a
    }

    fn refresh_all(&mut self, ctx: &egui::Context, verify: bool) {
        self.managed = ManagedConfig::load();
        self.tray_old = crate::tray::find_tray().is_some_and(|(_, same)| !same);
        self.runs = orchestrate::recent_runs(30);
        self.run_idx = self.run_idx.min(self.runs.len().saturating_sub(1));
        self.history = changes::history();


        self.start_scan(ctx, verify);
    }

    fn start_scan(&mut self, ctx: &egui::Context, verify: bool) {
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            crate::tasks::com_init();
            // Task Scheduler (COM, MTA) is only used off the UI thread.
            let r = (crate::scan_now(verify), takeover::self_task_installed(), takeover::self_task_problem());
            let _ = tx.send(r);
            ctx.request_repaint();
        });
        self.scan_rx = Some(rx);
    }

    fn toast(&mut self, ctx: &egui::Context, msg: impl Into<String>, tone: Tone, undo: Option<String>) {
        let now = ctx.input(|i| i.time);
        self.toasts.push(Toast { msg: msg.into(), tone, until: now + if undo.is_some() { 10.0 } else { 6.0 }, undo });
        if self.toasts.len() > 3 {
            self.toasts.remove(0);
        }
    }

    /// Change managed.json under its lock, on the current file (not this window's possibly stale copy).
    fn mutate(&mut self, ctx: &egui::Context, f: impl FnOnce(&mut ManagedConfig) -> Result<(), String>) {
        match ManagedConfig::update(f) {
            Ok((m, ())) => self.managed = m,
            Err(e) => {
                self.managed = ManagedConfig::load();
                self.toast(ctx, tf!("没有保存：{}", "Not saved: {}", e), Tone::Red, None);
            }
        }
    }

    /// A change to Windows or the configuration is in progress.
    fn busy(&self) -> bool {
        self.jobs.iter().any(|j| j.writes)
    }

    /// Run `f` on a worker thread in the COM multithreaded apartment, then `done` back in the window.
    fn work<R: Send + 'static>(&mut self, ctx: &egui::Context, label: String, writes: bool, f: impl FnOnce() -> R + Send + 'static, done: impl FnOnce(&mut App, &egui::Context, R) + Send + 'static) {
        if writes && self.old_tray(ctx) {
            return;
        }
        if writes && self.busy() {
            self.toast(ctx, t("上一个改动还没完成，请稍等", "The previous change is still in progress"), Tone::Yellow, None);
            return;
        }
        let (tx, rx) = channel::<Done>();
        let c = ctx.clone();
        let h = std::thread::spawn(move || {
            crate::tasks::com_init();
            let r = f();
            let _ = tx.send(Box::new(move |a, ctx| done(a, ctx, r)));
            c.request_repaint();
        });
        if writes {
            *WRITER.lock().unwrap() = Some(h);
        }
        self.jobs.push(Job { label, writes, rx });
    }

    /// A tray of another build does not share all locks and fields with this window: nothing is changed
    /// or launched next to it.
    fn old_tray(&mut self, ctx: &egui::Context) -> bool {
        self.tray_old = crate::tray::find_tray().is_some_and(|(_, same)| !same);
        if self.tray_old {
            self.toast(ctx, t("托盘还在运行另一个版本，先点上面的「重启托盘」", "The tray runs another version; click Restart tray first"), Tone::Yellow, None);
        }
        self.tray_old
    }

    fn finish_jobs(&mut self, ctx: &egui::Context) {
        let mut done = vec![];
        self.jobs.retain(|j| match j.rx.try_recv() {
            Ok(d) => {
                done.push(d);
                false
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => true,
            Err(_) => false,
        });
        for d in done {
            d(self, ctx);
        }
    }

    /// A change whose outcome is one sentence.
    fn change(&mut self, ctx: &egui::Context, label: &str, f: impl FnOnce() -> Result<String, String> + Send + 'static) {
        self.work(ctx, label.into(), true, f, |a, ctx, r| match r {
            Ok(s) => a.after_change(ctx, s, Tone::Green, None),
            Err(e) => a.after_change(ctx, e, Tone::Red, None),
        });
    }

    /// Launch all managed items (or only these), in a process of its own so closing the window does not stop it.
    fn launch(&mut self, ctx: &egui::Context, ids: Vec<String>) {
        use std::os::windows::process::CommandExt;
        if self.old_tray(ctx) {
            return;
        }
        if self.jobs.iter().any(|j| !j.writes) {
            self.toast(ctx, t("上一次启动还没结束", "The previous run has not finished"), Tone::Yellow, None);
            return;
        }
        let run_id = format!("{}-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"), &core::new_id()[..6]);
        match std::process::Command::new(paths::exe()).arg("--launch-managed").arg(format!("--run-id={run_id}")).args(ids).creation_flags(0x0800_0000).spawn() {
            Ok(mut child) => {
                self.toast(ctx, t("已开始按编排启动，结果见「启动时间线」", "Launching; see Timeline for results"), Tone::Blue, None);
                self.work(ctx, t("正在按编排启动…", "Launching…").into(), false, move || child.wait().is_ok_and(|s| s.success()), move |a, ctx, ok| {
                    a.runs = orchestrate::recent_runs(30);
                    a.tl_sel = None;
                    a.run_idx = 0;
                    match a.runs.iter().position(|r| r.run_id == run_id) {
                        Some(i) => a.run_idx = i,
                        None => return a.toast(ctx, t("这次启动没有留下记录，详情见日志", "This run left no record; see the log"), Tone::Red, None),
                    }
                    if !ok {
                        a.toast(ctx, t("有程序没有启动成功，见「启动时间线」", "Some programs did not start; see Timeline"), Tone::Red, None);
                    } else {
                        a.toast(ctx, t("启动完成", "Launch finished"), Tone::Green, None);
                    }
                });
            }
            Err(e) => self.toast(ctx, e.to_string(), Tone::Red, None),
        }
    }

    /// Save one setting; on failure the window shows what is really on disk.
    fn set_cfg(&mut self, ctx: &egui::Context, f: impl FnOnce(&mut AppConfig)) {
        match AppConfig::update(f) {
            Ok(c) => self.cfg = c,
            Err(e) => {
                self.cfg = AppConfig::load();
                self.toast(ctx, tf!("没有保存：{}", "Not saved: {}", e), Tone::Red, None);
            }
        }
        core::set_english(self.cfg.english);
    }

    /// ↑ / ↓ as -1 / +1, unless a dialog is open or something other than the search box has the focus.
    fn arrow(&self, ctx: &egui::Context) -> i32 {
        let free = ctx.memory(|m| m.focused()).is_none_or(|f| f == Id::new("search"));
        if !free || self.editor.is_some() || self.take.is_some() || self.confirm.is_some() || egui::Popup::is_any_open(ctx) {
            return 0;
        }
        ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) as i32 - i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) as i32)
    }

    fn after_change(&mut self, ctx: &egui::Context, msg: String, tone: Tone, undo: Option<String>) {
        self.toast(ctx, msg, tone, undo);
        self.refresh_all(ctx, false);
    }

    /// Ctrl+F search · F5 / Ctrl+R rescan · Ctrl+1..5 pages · Esc closes the detail panel, then clears the search.
    fn shortcuts(&mut self, ctx: &egui::Context) {
        use egui::{Key, Modifiers};
        if self.editor.is_some() || self.take.is_some() || self.confirm.is_some() || egui::Popup::is_any_open(ctx) {
            return;
        }
        let hit = |m: Modifiers, k: Key| ctx.input_mut(|i| i.consume_key(m, k));
        if hit(Modifiers::COMMAND, Key::F) {
            self.tab = Tab::Inventory;
            ctx.memory_mut(|m| m.request_focus(Id::new("search")));
        }
        if (hit(Modifiers::COMMAND, Key::R) || hit(Modifiers::NONE, Key::F5)) && self.scan_rx.is_none() {
            self.refresh_all(ctx, false);
        }
        for (k, tab) in [(Key::Num1, Tab::Inventory), (Key::Num2, Tab::Managed), (Key::Num3, Tab::Timeline), (Key::Num4, Tab::History), (Key::Num5, Tab::Settings)] {
            if hit(Modifiers::COMMAND, k) {
                self.tab = tab;
            }
        }
        if self.tab == Tab::Inventory && ctx.input(|i| i.key_pressed(Key::Escape)) {
            if self.selected.take().is_none() {
                self.filter.clear();
            }
        }
    }

    fn problems(&self) -> usize {
        self.scan.as_ref().map(|s| s.entries.iter().filter(|e| e.tier != Tier::Windows && is_problem(e)).count()).unwrap_or(0)
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if let Some(rx) = &self.scan_rx {
            let got = rx.try_recv();
            if matches!(got, Err(std::sync::mpsc::TryRecvError::Disconnected)) {
                self.scan_rx = None;
                self.toast(&ctx, t("扫描没有完成，请重新扫描", "The scan did not finish; rescan"), Tone::Red, None);
            } else if let Ok((r, ti, tp)) = got {
                self.task_known = true;
                self.task_installed = ti;
                self.task_problem = tp;
                self.scan = Some(r);
                self.scan_rx = None;
                if self.shot.is_some() && self.selected.is_none() {
                    self.selected = self.scan.as_ref().and_then(|s| s.entries.iter().find(|e| e.tier == Tier::Mine && e.managed).or(s.entries.first())).map(|e| e.id.clone());
                }
            }
        }
        self.finish_jobs(&ctx);
        self.shortcuts(&ctx);
        self.sidebar(ui, &ctx);
        egui::CentralPanel::default().frame(Frame::new().fill(BG).inner_margin(Margin { left: 28, right: 28, top: 22, bottom: 16 })).show(ui, |ui| {
            if self.tab != Tab::Settings {
                self.banner(ui, &ctx);
            }
            match self.tab {
                Tab::Inventory => self.inventory(ui, &ctx),
                Tab::Managed => self.managed_tab(ui, &ctx),
                Tab::Timeline => self.timeline(ui),
                Tab::History => self.history_tab(ui, &ctx),
                Tab::Settings => self.settings(ui, &ctx),
            }
        });
        self.editor_window(&ctx);
        self.take_window(&ctx);
        self.confirm_window(&ctx);
        self.toasts_ui(&ctx);
        self.shot_step(&ctx);
    }
}

// ================================================================ shell: sidebar, banner, toasts

fn nav_item(ui: &mut egui::Ui, icon: char, label: &str, selected: bool, badge: Option<(String, Tone)>) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::click());
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, 6, SELECTED);
        p.rect_filled(Rect::from_min_size(rect.left_top() + vec2(0.0, 10.0), vec2(3.0, 16.0)), 2, ACCENT);
    } else if resp.hovered() {
        p.rect_filled(rect, 6, HOVER);
    }
    p.text(rect.left_center() + vec2(14.0, 0.0), Align2::LEFT_CENTER, icon, FontId::new(15.0, icons()), if selected { ACCENT } else { TEXT2 });
    p.text(
        rect.left_center() + vec2(40.0, 0.0),
        Align2::LEFT_CENTER,
        label,
        FontId::new(13.0, if selected { semibold() } else { FontFamily::Proportional }),
        if selected { TEXT } else { TEXT2 },
    );
    if let Some((b, tone)) = badge {
        let w = chip_width(ui, &b);
        paint_chip(ui.painter(), rect.right_center() - vec2(w + 8.0, 0.0), &b, tone);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

impl App {
    fn sidebar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let problems = self.problems();
        let managed_n = self.managed.items.len();
        let last_bad = self.runs.first().map(|r| r.last.values().filter(|s| s.is_bad()).count());
        let resp = egui::Panel::left("nav").exact_size(212.0).resizable(false).frame(Frame::new().fill(SIDEBAR).inner_margin(Margin { left: 12, right: 12, top: 18, bottom: 14 })).show(ui, |ui| {
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(30.0, 30.0), Sense::hover());
                let logo = self.logo.get_or_insert_with(|| {
                    let img = egui::ColorImage::from_rgba_unmultiplied([90, 90], &crate::icon::render(90, false));
                    ctx.load_texture("logo", img, egui::TextureOptions::LINEAR)
                });
                ui.painter().image(logo.id(), r, Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.label(sbt("LogonLoom", 15.0, TEXT));
                    ui.label(txt(t("自启管理 · 登录编排", "Autostart · logon orchestration"), 11.0, TEXT3));
                });
            });
            ui.add_space(22.0);
            ui.spacing_mut().item_spacing.y = 2.0;
            let items = [
                (Tab::Inventory, I_LIST, t("全部自启项", "Autostart entries"), (problems > 0).then(|| (problems.to_string(), Tone::Yellow))),
                (Tab::Managed, I_FLOW, t("启动编排", "Orchestration"), (managed_n > 0).then(|| (managed_n.to_string(), Tone::Blue))),
                (Tab::Timeline, I_CLOCK, t("启动时间线", "Timeline"), last_bad.filter(|n| *n > 0).map(|n| (n.to_string(), Tone::Red))),
                (Tab::History, I_HISTORY, t("修改记录", "History"), None),
                (Tab::Settings, I_SETTINGS, t("设置", "Settings"), None),
            ];
            for (n, (tab, icon, label, badge)) in items.into_iter().enumerate() {
                if nav_item(ui, icon, label, self.tab == tab, badge).on_hover_text(format!("Ctrl+{}", n + 1)).clicked() {
                    self.tab = tab;
                }
            }
            ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.horizontal(|ui| {
                    match &self.scan {
                        _ if !self.jobs.is_empty() => {
                            ui.label(txt(&self.jobs.last().unwrap().label, 11.0, TEXT2));
                        }
                        Some(s) => {
                            ui.label(txt(tf!("{} 项 · {} ms", "{} entries · {} ms", s.entries.len(), s.took_ms), 11.0, TEXT3));
                        }
                        None => {
                            ui.label(txt(t("正在扫描…", "Scanning…"), 11.0, TEXT3));
                        }
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.scan_rx.is_some() || !self.jobs.is_empty() {
                            ui.spinner();
                        } else if icon_button(ui, I_REFRESH, t("重新扫描 (F5)", "Rescan (F5)")).clicked() {
                            self.refresh_all(ctx, false);
                        }
                    });
                });
                let (label, tone) = if !self.task_known {
                    (t("正在检查登录任务…", "Checking logon task…"), Tone::Gray)
                } else if self.task_problem.is_some() {
                    (t("登录任务有问题", "Logon task needs repair"), Tone::Red)
                } else if self.task_installed {
                    (t("登录时自动运行", "Runs at logon"), Tone::Green)
                } else {
                    (t("登录时不会运行", "Not running at logon"), Tone::Yellow)
                };
                if clickable_chip(ui, label, tone).on_hover_text(t("点击查看设置", "open Settings")).clicked() {
                    self.tab = Tab::Settings;
                }
            });
        });
        let r = resp.response.rect;
        ui.painter().vline(r.right(), r.y_range(), Stroke::new(1.0, BORDER));
    }

    fn banner(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.tray_old && self.shot.is_none() {
            let mut go = false;
            let (bg, border, fg) = Tone::Yellow.colors();
            Frame::new().fill(bg).stroke(Stroke::new(1.0, border)).corner_radius(8).inner_margin(Margin::symmetric(14, 10)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(ico(I_WARN, 14.0, WARNING));
                    ui.label(txt(t("LogonLoom 已更新，但托盘还是旧版。重启托盘后才能修改和启动；已启动的程序不受影响。", "LogonLoom was updated but the tray is still the old version. Restart it to make changes; running programs are not touched."), 13.0, fg));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        go = ui.button(t("重启托盘", "Restart tray")).clicked();
                    });
                });
            });
            ui.add_space(14.0);
            if go && self.jobs.is_empty() {
                self.work(ctx, t("正在重启托盘…", "Restarting the tray…").into(), false, crate::tray::restart_tray, |a, ctx, r| match r {
                    Ok(()) => a.after_change(ctx, t("托盘已是新版", "The tray now runs this version").into(), Tone::Green, None),
                    Err(e) => a.after_change(ctx, e, Tone::Red, None),
                });
            }
        }
        // Screenshots are often taken from a development build, where "points elsewhere" is expected.
        if !self.task_known || self.shot.is_some() || (self.task_installed && self.task_problem.is_none()) {
            return;
        }
        let msg = self.task_problem.clone().unwrap_or_else(|| t("LogonLoom 还不会在登录时运行，「启动编排」里的程序开机不会被启动。", "LogonLoom does not run at logon yet, so managed programs will not start.").into());
        let (bg, border, fg) = Tone::Yellow.colors();
        let mut fix = false;
        Frame::new().fill(bg).stroke(Stroke::new(1.0, border)).corner_radius(8).inner_margin(Margin::symmetric(14, 10)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(ico(I_WARN, 14.0, WARNING));
                ui.add(egui::Label::new(txt(msg, 13.0, fg)).wrap());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button(if self.task_installed || self.task_problem.is_some() { t("修复", "Repair") } else { t("立即开启", "Turn on") }).clicked() {
                        fix = true;
                    }
                });
            });
        });
        ui.add_space(14.0);
        if fix {
            self.change(ctx, t("正在创建登录任务…", "Creating the logon task…"), || takeover::install_self_task().map(|_| t("已创建登录任务", "Logon task created").into()));
        }
    }

    fn toasts_ui(&mut self, ctx: &egui::Context) {
        let now = ctx.input(|i| i.time);
        self.toasts.retain(|t| t.until > now);
        if self.toasts.is_empty() {
            return;
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(500));
        let mut undo: Option<usize> = None;
        let mut close: Option<usize> = None;
        let area = egui::Area::new(Id::new("toasts")).anchor(Align2::RIGHT_BOTTOM, vec2(-24.0, -20.0)).order(egui::Order::Foreground).show(ctx, |ui| {
            for (i, toast) in self.toasts.iter().enumerate() {
                Frame::new()
                    .fill(RAISED)
                    .stroke(Stroke::new(1.0, BORDER_STRONG))
                    .corner_radius(8)
                    .inner_margin(Margin::symmetric(14, 10))
                    .shadow(egui::epaint::Shadow { offset: [0, 6], blur: 18, spread: 0, color: Color32::from_black_alpha(110) })
                    .show(ui, |ui| {
                        ui.set_max_width(440.0);
                        ui.horizontal(|ui| {
                            let (r, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                            ui.painter().circle_filled(r.center(), 4.0, toast.tone.solid());
                            ui.add(egui::Label::new(txt(&toast.msg, 13.0, TEXT)).wrap());
                            if toast.undo.is_some() && ui.button(t("撤销", "Undo")).clicked() {
                                undo = Some(i);
                            }
                            if icon_button(ui, I_CLOSE, "").clicked() {
                                close = Some(i);
                            }
                        });
                    });
                ui.add_space(8.0);
            }
        });
        // Hovering keeps them up, so "Undo" never vanishes under the pointer.
        if area.response.contains_pointer() {
            for t in self.toasts.iter_mut() {
                t.until = t.until.max(now + 3.0);
            }
        }
        if let Some(i) = undo.filter(|_| !self.busy()) {
            let op = self.toasts.remove(i).undo.unwrap_or_default();
            self.change(ctx, t("正在撤销…", "Undoing…"), move || changes::undo(&op));
        } else if let Some(i) = close {
            self.toasts.remove(i);
        }
    }
}

// ================================================================ inventory

impl App {
    fn inventory(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut verify = false;
        let sub = t("注册表 Run、启动文件夹、计划任务、服务和特殊入口，全在这里", "Run keys, Startup folders, tasks, services and special entries");
        let filter = &mut self.filter;
        let scanning = self.scan_rx.is_some();
        page_header(ui, t("全部自启项", "Autostart entries"), sub, |ui| {
            ui.add_enabled_ui(!scanning, |ui| {
                if button(ui, if scanning { t("正在检查…", "Checking…") } else if self.verified { t("重新校验签名", "Verify again") } else { t("校验签名", "Verify signatures") }).on_hover_text(t("检查每个程序的数字签名，会慢几秒", "checks signatures; a few seconds slower")).clicked() {
                    verify = true;
                }
            });
            let r = ui.add(egui::TextEdit::singleline(filter).id(Id::new("search")).hint_text(t("筛选名称、命令、发布者…", "Filter name, command…")).desired_width(270.0).min_size(vec2(0.0, 30.0)).vertical_align(Align::Center).margin(Margin { left: 30, right: 28, top: 4, bottom: 4 }));
            ui.painter().text(r.rect.left_center() + vec2(10.0, 0.0), Align2::LEFT_CENTER, I_SEARCH, FontId::new(12.0, icons()), TEXT3);
            if filter.is_empty() && !r.has_focus() {
                let k = Rect::from_center_size(r.rect.right_center() - vec2(30.0, 0.0), vec2(44.0, 18.0));
                ui.painter().rect_filled(k, 4, RAISED);
                ui.painter().rect_stroke(k, 4, Stroke::new(1.0, BORDER), StrokeKind::Inside);
                ui.painter().text(k.center(), Align2::CENTER_CENTER, "Ctrl+F", FontId::new(10.0, FontFamily::Monospace), TEXT3);
            }
            if !filter.is_empty() {
                let x = Rect::from_center_size(r.rect.right_center() - vec2(15.0, 0.0), vec2(22.0, 22.0));
                if ui.interact(x, Id::new("search_clear"), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    filter.clear();
                }
                ui.painter().text(x.center(), Align2::CENTER_CENTER, I_CLOSE, FontId::new(10.0, icons()), TEXT2);
            }
        });
        if verify {
            self.verified = true;
            self.start_scan(ctx, true);
        }
        let Some(scan) = self.scan.as_ref() else {
            ui.add_space(40.0);
            ui.vertical_centered(|ui| {
                ui.spinner();
                ui.label(txt(t("正在扫描自启项…", "Scanning…"), 13.0, TEXT3));
            });
            return;
        };
        for e in &scan.errors {
            ui.colored_label(DANGER, e);
        }

        let visible = |e: &&StartupEntry| e.tier != Tier::Windows;
        let n_all = scan.entries.iter().filter(visible).count();
        let n_prob = scan.entries.iter().filter(visible).filter(|e| is_problem(e)).count();
        let n_man = scan.entries.iter().filter(|e| e.managed).count();
        let n_svc = scan.entries.iter().filter(visible).filter(|e| e.kind == SourceKind::Service).count();
        let n_win = scan.entries.iter().filter(|e| e.tier == Tier::Windows).count();
        let mut flt = self.inv_filter;
        let mut hide_svc = self.hide_services;
        let mut show_win = !self.collapsed.contains(&Tier::Windows);
        ui.horizontal(|ui| {
            if pill(ui, &tf!("全部  {}", "All  {}", n_all), flt == InvFilter::All).clicked() {
                flt = InvFilter::All;
            }
            if dot_pill(ui, &tf!("有问题  {}", "Problems  {}", n_prob), flt == InvFilter::Problems, (n_prob > 0).then_some(WARNING)).clicked() {
                flt = InvFilter::Problems;
            }
            if dot_pill(ui, &tf!("已交给 LogonLoom  {}", "Managed  {}", n_man), flt == InvFilter::Managed, (n_man > 0).then_some(ACCENT)).clicked() {
                flt = InvFilter::Managed;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if check_pill(ui, &tf!("Windows 自带  {}", "Windows  {}", n_win), show_win).on_hover_text(t("Windows 自带的项目只读，默认折叠在最下面", "Windows' own entries are read-only and folded at the bottom")).clicked() {
                    show_win = !show_win;
                }
                if check_pill(ui, &tf!("服务  {}", "Services  {}", n_svc), !hide_svc).on_hover_text(t("取消勾选就只看登录时启动的程序，不看后台服务", "untick to see only programs started at logon")).clicked() {
                    hide_svc = !hide_svc;
                }
            });
        });
        ui.add_space(10.0);

        let f = self.filter.to_lowercase();
        let pass = |e: &StartupEntry| -> bool {
            let text_ok = f.is_empty() || e.name.to_lowercase().contains(&f) || e.raw_command.to_lowercase().contains(&f) || e.publisher.to_lowercase().contains(&f) || e.source_label.to_lowercase().contains(&f);
            let kind_ok = match flt {
                InvFilter::All => true,
                InvFilter::Problems => is_problem(e),
                InvFilter::Managed => e.managed,
            };
            text_ok && kind_ok && !(hide_svc && e.kind == SourceKind::Service)
        };

        let mut action: Option<(String, &'static str)> = None;
        let mut selected = self.selected.clone();
        let mut collapsed = self.collapsed.clone();
        if show_win {
            collapsed.remove(&Tier::Windows);
        } else {
            collapsed.insert(Tier::Windows);
        }
        let arrow = self.arrow(ctx);
        let scroll_sel = std::mem::take(&mut self.scroll_sel);
        let mut order: Vec<String> = vec![];
        let managed = &self.managed;
        let cfg = &self.cfg;

        let mut table_rect = ui.available_rect_before_wrap();
        // Details of the selected entry, docked at the bottom.
        if let Some(e) = selected.as_ref().and_then(|id| scan.entries.iter().find(|e| &e.id == id)) {
            // Placed by the height it had last frame: an egui panel keeps the height of its first, still
            // narrow layout and would leave a gap.
            let key = egui::Id::new("detail_height");
            let h: f32 = ctx.data(|d| d.get_temp(key)).unwrap_or(150.0);
            let avail = ui.available_rect_before_wrap();
            let mut dock = ui.new_child(UiBuilder::new().max_rect(Rect::from_min_max(egui::pos2(avail.left(), avail.bottom() - h), avail.max)));
            table_rect.max.y = (avail.bottom() - h - 12.0).max(avail.top() + 80.0);
            let shown = card()
                .inner_margin(Margin::same(16))
                .show(&mut dock, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(sbt(&e.name, 15.0, TEXT));
                        if let Some((s, tone)) = entry_status(e) {
                            chip(ui, s, tone);
                        }
                        if e.managed {
                            chip(ui, t("由 LogonLoom 启动", "started by LogonLoom"), Tone::Blue);
                        }
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if icon_button(ui, I_CLOSE, t("关闭", "Close")).clicked() {
                                selected = None;
                            }
                            if button(ui, t("复制命令", "Copy command")).clicked() {
                                action = Some((e.id.clone(), "copy"));
                            }
                            let there = e.kind == SourceKind::StartupFolder || e.file == FileState::Present;
                            ui.add_enabled_ui(there, |ui| {
                                if button(ui, t("打开所在位置", "Open location")).on_disabled_hover_text(t("程序文件不存在", "the program file does not exist")).clicked() {
                                    open_location(e);
                                }
                            });
                            // Auto-classified "mine" entries (managed ones, LogonLoom itself) have nothing to toggle.
                            if (cfg.is_mine(&e.id) || e.tier != Tier::Mine) && button(ui, if cfg.is_mine(&e.id) { t("取消「我的」", "Unmark mine") } else { t("标记为「我的」", "Mark as mine") }).clicked() {
                                action = Some((e.id.clone(), "mine"));
                            }
                            if e.managed {
                                if primary_ico_button(ui, I_FLOW, t("在启动编排中查看", "Open in Orchestration")).clicked() {
                                    action = Some((e.id.clone(), "goto"));
                                }
                            } else if e.can_take_over && primary_button(ui, t("交给 LogonLoom 启动…", "Take over…")).clicked() {
                                action = Some((e.id.clone(), "take"));
                            }
                        });
                    });
                    ui.add_space(8.0);
                    // Every field is visible; only a very long command or description is shortened (hover shows all).
                    egui::Grid::new("detail_grid").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
                        let row = |ui: &mut egui::Ui, k: &str, v: &str, mono: bool| {
                            ui.label(txt(k, 12.0, TEXT3));
                            let s = short(v, 420);
                            let rt = if mono { RichText::new(&s).monospace().color(TEXT) } else { txt(&s, 12.0, TEXT2) };
                            let r = ui.add(egui::Label::new(rt).wrap().selectable(true));
                            if s != v {
                                r.on_hover_text(v);
                            }
                            ui.end_row();
                        };
                        row(ui, t("命令", "Command"), &e.raw_command, true);
                        row(ui, t("位置", "Location"), &tf!("{} · {}", "{} · {}", e.source_label, e.location), false);
                        if !e.extra.is_empty() {
                            row(ui, t("说明", "Details"), &e.extra, false);
                        }
                        if !e.health_note.is_empty() {
                            row(ui, t("检查结果", "Check"), &e.health_note, false);
                        }
                        let pubs = if e.signature.is_empty() { e.publisher.clone() } else { format!("{} · {}", e.publisher, e.signature) };
                        if !pubs.trim().is_empty() {
                            row(ui, t("发布者", "Publisher"), &pubs, false);
                        }
                        if !e.can_toggle && !e.toggle_block.is_empty() {
                            row(ui, t("不能开关", "Not switchable"), &e.toggle_block, false);
                        }
                    });
                });
            let now = shown.response.rect.height();
            if (now - h).abs() > 0.5 {
                ctx.data_mut(|d| d.insert_temp(key, now));
                ctx.request_discard("detail height");
            }
        }

        let mut table = ui.new_child(UiBuilder::new().max_rect(table_rect));
        let ui = &mut table;
        let widths = [52.0, 0.0, 130.0, 128.0, 190.0, 30.0];
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            header_row(ui, &widths, &["", t("名称", "Name"), t("状态", "Status"), t("来源", "Source"), t("发布者", "Publisher"), ""]);
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                let mut shown = 0;
                for tier in [Tier::Mine, Tier::ThirdParty, Tier::Windows] {
                    let list: Vec<&StartupEntry> = scan.entries.iter().filter(|e| e.tier == tier).filter(|e| pass(e)).collect();
                    if list.is_empty() {
                        continue;
                    }
                    shown += list.len();
                    let title = match tier {
                        Tier::Mine => t("我的", "Mine"),
                        Tier::ThirdParty => t("第三方", "Third-party"),
                        Tier::Windows => t("Windows 自带 · 只读", "Windows · read-only"),
                    };
                    let is_col = collapsed.contains(&tier);
                    let (hr, hresp) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::click());
                    let p = ui.painter();
                    p.rect_filled(hr, 0, if hresp.hovered() { HOVER } else { pal::c(0x151920) });
                    p.text(hr.left_center() + vec2(14.0, 0.0), Align2::LEFT_CENTER, if is_col { I_CHEV_R } else { I_CHEV_D }, FontId::new(10.0, icons()), TEXT3);
                    let mut tx = hr.left() + 32.0;
                    if tier == Tier::Mine {
                        p.circle_filled(egui::pos2(tx + 3.0, hr.center().y), 3.0, ACCENT);
                        tx += 12.0;
                    }
                    let tr = p.text(egui::pos2(tx, hr.center().y), Align2::LEFT_CENTER, title, FontId::new(13.0, semibold()), if tier == Tier::Windows { TEXT2 } else { TEXT });
                    p.text(tr.right_center() + vec2(8.0, 0.0), Align2::LEFT_CENTER, list.len().to_string(), FontId::new(12.0, FontFamily::Proportional), TEXT3);
                    p.hline(hr.x_range(), hr.bottom() - 0.5, Stroke::new(1.0, BORDER));
                    if hresp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        if is_col {
                            collapsed.remove(&tier);
                        } else {
                            collapsed.insert(tier);
                        }
                    }
                    if is_col {
                        continue;
                    }
                    for e in list {
                        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::click());
                        order.push(e.id.clone());
                        if scroll_sel && selected.as_ref() == Some(&e.id) {
                            ui.scroll_to_rect(rect.expand2(vec2(0.0, 36.0)), None);
                        }
                        if !ui.is_rect_visible(rect) {
                            continue;
                        }
                        let sel = selected.as_deref() == Some(e.id.as_str());
                        let p = ui.painter();
                        if sel {
                            p.rect_filled(rect, 0, SELECTED);
                            p.rect_filled(Rect::from_min_size(rect.min, vec2(2.0, rect.height())), 0, ACCENT);
                        } else if ui.rect_contains_pointer(rect) {
                            p.rect_filled(rect, 0, HOVER);
                        }
                        p.hline(rect.x_range(), rect.bottom() - 0.5, Stroke::new(1.0, pal::c(0x1E232C)));
                        let c = split(rect, &widths);
                        let dim = tier == Tier::Windows;
                        cell(ui, c[0], |ui| {
                            if e.managed {
                                // Not "off": LogonLoom starts it. A badge, not a grey switch.
                                if managed_badge(ui).on_hover_text(t("由 LogonLoom 编排启动 · 点击前往「启动编排」", "started by LogonLoom · click to open Orchestration")).clicked() {
                                    action = Some((e.id.clone(), "goto"));
                                }
                                return;
                            }
                            let on = e.state != NativeState::Disabled;
                            if !e.can_toggle {
                                let r = locked_switch(ui, on);
                                let r = if e.toggle_block.is_empty() { r } else { r.on_hover_text(&e.toggle_block) };
                                if r.clicked() {
                                    action = Some((e.id.clone(), "locked"));
                                }
                                return;
                            }
                            if switch(ui, on, true).clicked() {
                                action = Some((e.id.clone(), if on { "disable" } else { "enable" }));
                            }
                        });
                        cell(ui, c[1], |ui| {
                            let tag = if e.managed {
                                managed.items.iter().find(|i| i.origin.as_ref().is_some_and(|o| o.entry_id == e.id)).map(|i| tf!("LogonLoom · {}", "LogonLoom · {}", group_title(i.group).0)).or(Some("LogonLoom".to_string()))
                            } else {
                                None
                            };
                            let reserve = tag.as_ref().map(|s| chip_width(ui, s) + 10.0).unwrap_or(0.0);
                            let mut name = RichText::new(&e.name).size(13.0).color(if dim { TEXT2 } else { TEXT });
                            if e.file == FileState::Missing {
                                name = name.strikethrough().color(if sel { TEXT2 } else { TEXT3 });
                            }
                            ui.allocate_ui_with_layout(vec2((ui.available_width() - reserve).max(40.0), 36.0), Layout::left_to_right(Align::Center), |ui| {
                                ui.add(egui::Label::new(name).truncate()).on_hover_text(&e.raw_command);
                            });
                            if let Some(tag) = tag {
                                if clickable_chip(ui, &tag, Tone::Blue).on_hover_text(t("前往「启动编排」", "open in Orchestration")).clicked() {
                                    action = Some((e.id.clone(), "goto"));
                                }
                            }
                        });
                        cell(ui, c[2], |ui| {
                            if let Some((s, tone)) = entry_status(e) {
                                let r = chip(ui, s, tone);
                                if !e.health_note.is_empty() {
                                    r.on_hover_text(&e.health_note);
                                }
                            }
                        });
                        cell(ui, c[3], |ui| {
                            ui.add(egui::Label::new(txt(&e.source_label, 12.0, TEXT2)).truncate()).on_hover_text(&e.location);
                        });
                        cell(ui, c[4], |ui| {
                            if !e.signature.is_empty() {
                                let good = e.signature == t("已签名", "signed");
                                ui.label(ico(if good { I_CHECK } else { I_WARN }, 11.0, if good { SUCCESS } else { WARNING })).on_hover_text(&e.signature);
                            }
                            ui.add(egui::Label::new(txt(if e.publisher.is_empty() { "—" } else { &e.publisher }, 12.0, if e.publisher.is_empty() && !sel { TEXT3 } else { TEXT2 })).truncate());
                        });
                        cell(ui, c[5], |ui| {
                            if let Some(a) = entry_menu(ui, e, cfg.is_mine(&e.id)) {
                                action = Some((e.id.clone(), a));
                            }
                        });
                        if resp.clicked() {
                            selected = if sel { None } else { Some(e.id.clone()) };
                        }
                    }
                }
                if shown == 0 {
                    ui.add_space(30.0);
                    ui.vertical_centered(|ui| {
                        ui.label(txt(t("没有符合筛选的项目", "Nothing matches the filter"), 13.0, TEXT3));
                        ui.add_space(8.0);
                        if button(ui, t("清除筛选", "Clear filters")).clicked() {
                            action = Some((String::new(), "clear"));
                        }
                    });
                    ui.add_space(30.0);
                }
            });
        });
        if arrow != 0 && !order.is_empty() {
            let i = match selected.as_ref().and_then(|s| order.iter().position(|x| x == s)) {
                Some(p) => (p as i32 + arrow).clamp(0, order.len() as i32 - 1),
                None => 0,
            };
            selected = Some(order[i as usize].clone());
            self.scroll_sel = true;
            ctx.request_repaint();
        }
        self.inv_filter = flt;
        self.hide_services = hide_svc;
        self.selected = selected;
        self.collapsed = collapsed;

        if let Some((_, "clear")) = action {
            self.filter.clear();
            self.inv_filter = InvFilter::All;
            self.hide_services = false;
            return;
        }
        if let Some((id, what)) = action {
            let Some(e) = self.scan.as_ref().and_then(|s| s.entries.iter().find(|x| x.id == id)).cloned() else { return };
            match what {
                "enable" | "disable" => {
                    let en = what == "enable";
                    let name = e.name.clone();
                    self.work(ctx, t("正在修改…", "Changing…").into(), true, move || changes::set_enabled(&e, en, if en { Action::Enable } else { Action::Disable }, None, ""), move |a, ctx, r| match r {
                        Ok(rec) => a.after_change(ctx, tf!("已{}「{}」", "{} '{}'", if en { t("启用", "Enabled") } else { t("停用", "Disabled") }, name), Tone::Green, Some(rec.op_id)),
                        Err(err) => a.after_change(ctx, tf!("没有改动「{}」：{}", "'{}' not changed: {}", name, err), Tone::Red, None),
                    });
                }
                "mine" => {
                    let was = self.cfg.is_mine(&e.id);
                    self.set_cfg(ctx, |c| {
                        c.mine_ids.retain(|x| x != &e.id);
                        if !was {
                            c.mine_ids.push(e.id.clone());
                        }
                    });
                    self.start_scan(ctx, false);
                }
                "details" => self.selected = Some(e.id.clone()),
                "locked" => {
                    self.selected = Some(e.id.clone());
                    let why = if e.toggle_block.is_empty() { t("这个入口没有开关", "this entry has no switch").to_string() } else { e.toggle_block.clone() };
                    self.toast(ctx, tf!("「{}」不能在这里开关：{}", "'{}' cannot be switched here: {}", e.name, why), Tone::Yellow, None);
                }
                "copy" => {
                    ctx.copy_text(e.raw_command.clone());
                    self.toast(ctx, t("已复制命令", "Command copied"), Tone::Green, None);
                }
                "goto" => {
                    self.focus_item = self.managed.items.iter().find(|i| i.origin.as_ref().is_some_and(|o| o.entry_id == e.id)).map(|i| i.id.clone());
                    self.tab = Tab::Managed;
                }
                "take" => self.take = Some(TakeDialog { entry: e, group: Group::Medium, delay: 0 }),
                _ => {}
            }
        }
    }

    fn take_window(&mut self, ctx: &egui::Context) {
        let busy = self.busy();
        let Some(d) = self.take.as_mut() else { return };
        // Enter confirms, unless it is being used inside a field.
        let mut go = !busy && ctx.memory(|m| m.focused()).is_none() && !egui::Popup::is_any_open(ctx) && ctx.input(|i| i.key_pressed(egui::Key::Enter));
        let mut cancel = false;
        let resp = egui::Modal::new(Id::new("take")).frame(card().corner_radius(10).inner_margin(Margin::same(22))).show(ctx, |ui| {
            ui.set_width(520.0);
            ui.label(sbt(t("交给 LogonLoom 启动", "Let LogonLoom start it"), 17.0, TEXT));
            ui.add_space(10.0);
            ui.label(sbt(&d.entry.name, 14.0, TEXT));
            ui.add(egui::Label::new(RichText::new(&d.entry.raw_command).monospace().color(TEXT2)).wrap());
            ui.add_space(10.0);
            ui.add(egui::Label::new(txt(t("Windows 里原来的自启项会保留，只是被关掉；以后在「启动编排」里点「释放」，就原样恢复。", "The original entry is kept but switched off; Release in Orchestration restores it exactly."), 12.0, TEXT2)).wrap());
            ui.add_space(12.0);
            egui::Grid::new("take_grid").num_columns(2).spacing([14.0, 8.0]).show(ui, |ui| {
                ui.label(txt(t("分组", "Group"), 13.0, TEXT2));
                egui::ComboBox::from_id_salt("tg").selected_text(d.group.label()).show_ui(ui, |ui| {
                    for g in Group::ALL {
                        ui.selectable_value(&mut d.group, g, g.label());
                    }
                });
                ui.end_row();
                ui.label(txt(t("登录后延迟", "Delay after logon"), 13.0, TEXT2));
                ui.add(egui::DragValue::new(&mut d.delay).range(0..=3600).suffix(t(" 秒", " s")));
                ui.end_row();
            });
            ui.add_space(16.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if primary_button(ui, t("接管", "Take over")).clicked() && !busy {
                    go = true;
                }
                if button(ui, t("取消", "Cancel")).clicked() {
                    cancel = true;
                }
            });
        });
        if go {
            let d = self.take.take().unwrap();
            self.change(ctx, t("正在接管…", "Taking over…"), move || {
                takeover::take(&d.entry, d.group, d.delay, &|_| Ok(()))
                    .map(|it| tf!("「{}」已交给 LogonLoom，下次登录由它启动", "'{}' is now started by LogonLoom", it.name))
                    .map_err(|e| tf!("没有接管：{}", "Not taken over: {}", e))
            });
        } else if cancel || resp.should_close() {
            self.take = None;
        }
    }
}

fn entry_menu(ui: &mut egui::Ui, e: &StartupEntry, mine: bool) -> Option<&'static str> {
    let mut out = None;
    ui.menu_button(ico(I_MORE, 13.0, TEXT2), |ui| {
        ui.set_min_width(200.0);
        if e.can_take_over && !e.managed && ui.button(t("交给 LogonLoom 启动…", "Take over…")).clicked() {
            out = Some("take");
            ui.close();
        }
        if ui.button(t("查看详情", "Details")).clicked() {
            out = Some("details");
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

// ================================================================ orchestration

impl App {
    fn managed_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut add = false;
        let mut pick = false;
        let mut launch = false;
        let mut run_one: Option<String> = None;
        let mut changed = false;
        let managed = &mut self.managed;
        page_header(ui, t("启动编排", "Orchestration"), t("登录后由 LogonLoom 按分组、依赖和条件依次启动", "LogonLoom starts these after logon, by group, dependency and condition"), |ui| {
            if primary_ico_button(ui, I_PLAY, t("立即按编排启动", "Launch now")).on_hover_text(t("已在运行的会跳过，不会重启", "running programs are skipped, never restarted")).clicked() {
                launch = true;
            }
            if ico_button(ui, I_ADD, t("添加程序", "Add program")).clicked() {
                add = true;
            }
            if button(ui, t("从自启项接管…", "Take over an entry…")).clicked() {
                pick = true;
            }
            let policy = ico_txt(I_SETTINGS, &tf!("最多同时 {} 个", "up to {} at once", managed.max_concurrency), 13.0, FontFamily::Proportional, TEXT2);
            egui::containers::menu::MenuButton::from_button(egui::Button::new(policy).min_size(vec2(0.0, 30.0))).ui(ui, |ui| {
                ui.set_min_width(260.0);
                ui.label(sbt(t("编排策略", "Policy"), 13.0, TEXT));
                ui.add_space(4.0);
                egui::Grid::new("pol").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                    ui.label(txt(t("同时启动上限", "Max parallel"), 12.0, TEXT2));
                    changed |= ui.add(egui::DragValue::new(&mut managed.max_concurrency).range(1..=16)).changed();
                    ui.end_row();
                    ui.label(txt(t("「延后」组等待", "Delayed group wait"), 12.0, TEXT2));
                    let mut dl = *managed.group_delays.get(&Group::Delayed).unwrap_or(&30);
                    if ui.add(egui::DragValue::new(&mut dl).range(0..=600).suffix(t(" 秒", " s"))).changed() {
                        managed.group_delays.insert(Group::Delayed, dl);
                        changed = true;
                    }
                    ui.end_row();
                });
            })
            .0
            .on_hover_text(t("编排策略", "Policy"));
        });
        if pick {
            self.tab = Tab::Inventory;
            self.inv_filter = InvFilter::All;
            self.toast(ctx, t("选中一项，点「交给 LogonLoom 启动…」", "Select an entry, then Take over…"), Tone::Blue, None);
            return;
        }
        if changed {
            let (mc, dl) = (self.managed.max_concurrency, self.managed.group_delays.get(&Group::Delayed).copied());
            self.mutate(ctx, |c| {
                c.max_concurrency = mc;
                if let Some(d) = dl {
                    c.group_delays.insert(Group::Delayed, d);
                }
                Ok(())
            });
        }
        if add {
            let it = ManagedItem::new("", Target { kind: TargetKind::Exe, path: String::new(), args: String::new(), work_dir: String::new(), ps_bypass: false, use_pwsh: false });
            self.editor = Some(Editor { orig: it.clone(), item: it, is_new: true, deps: String::new(), wait_for: String::new(), ready_when: String::new(), errors: vec![] });
        }
        if launch {
            self.launch(ctx, vec![]);
        }
        for e in self.managed.validate() {
            ui.colored_label(DANGER, e);
        }

        let last: Option<&RunSummary> = self.runs.first();
        let mut edit: Option<String> = None;
        let mut release: Option<String> = None;
        let mut toggle: Option<String> = None;
        let mut moves: Option<(String, i32)> = None;
        let mut jump: Option<String> = None;
        let mut add_to: Option<Group> = None;
        let focus = self.focus_item.take();
        let now = ctx.input(|i| i.time);
        if let Some(f) = &focus {
            self.flash = Some((f.clone(), now + 1.4));
        }
        self.flash = self.flash.take().filter(|f| f.1 > now);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for g in Group::ALL {
                let mut items: Vec<&ManagedItem> = self.managed.items.iter().filter(|i| i.group == g).collect();
                items.sort_by_key(|i| i.order);
                let (title, desc) = group_title(g);
                let gd = self.managed.group_delays.get(&g).copied().unwrap_or(0);
                let sub = if gd > 0 { tf!("{} · +{} 秒", "{} · +{}s", desc, gd) } else { desc.to_string() };
                if items.is_empty() {
                    // One light line, no empty box. Hover offers to add here.
                    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::hover());
                    let hov = ui.rect_contains_pointer(r);
                    if hov {
                        ui.painter().rect_filled(r, 6, HOVER);
                    }
                    ui.painter().hline(r.x_range(), r.bottom(), Stroke::new(1.0, BORDER));
                    ui.painter().text(r.left_center() + vec2(4.0, 0.0), Align2::LEFT_CENTER, title, FontId::new(13.0, semibold()), TEXT2);
                    ui.painter().text(r.left_center() + vec2(48.0, 0.0), Align2::LEFT_CENTER, if gd > 0 { tf!("暂无程序 · 其他程序之后再等 {} 秒", "nothing here · waits {} s more", gd) } else { t("暂无程序", "nothing here").into() }, FontId::new(12.0, FontFamily::Proportional), TEXT3);
                    let b = Rect::from_min_max(egui::pos2(r.right() - 72.0, r.top() + 3.0), r.right_bottom() - vec2(4.0, 3.0));
                    let job = ico_txt(I_ADD, t("添加", "Add"), 12.0, FontFamily::Proportional, if hov { TEXT } else { TEXT3 });
                    if ui.put(b, egui::Button::new(job).frame_when_inactive(false)).clicked() {
                        add_to = Some(g);
                    }
                } else {
                    section_title(ui, &tf!("{} · {} 个", "{} · {}", title, items.len()), &sub);
                }
                if items.is_empty() {
                    ui.add_space(8.0);
                    continue;
                }
                let n = items.len();
                card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    for (k, it) in items.iter().enumerate() {
                        if k > 0 {
                            let r = ui.available_rect_before_wrap();
                            ui.painter().hline(r.x_range(), r.top(), Stroke::new(1.0, BORDER));
                        }
                        let shown = Frame::new().inner_margin(Margin::symmetric(16, 12)).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                if switch(ui, it.enabled, true).on_hover_text(t("暂停 / 恢复这一项", "pause / resume")).clicked() {
                                    toggle = Some(it.id.clone());
                                }
                                ui.add_space(4.0);
                                ui.label(sbt(&it.name, 14.0, if it.enabled { TEXT } else { TEXT3 })).on_hover_text(&it.target.path);
                                if let Some(s) = last.and_then(|r| r.last.get(&it.id)) {
                                    let tone = state_tone(*s);
                                    // How long it took, for the states where that says something.
                                    let secs = last.and_then(|r| r.events.iter().rev().find(|e| e.item_id == it.id)).filter(|_| matches!(s, ItemState::Ready | ItemState::TimedOut)).map(|e| format!(" · {}", fmt_secs(e.offset))).unwrap_or_default();
                                    if clickable_chip(ui, &tf!("上次：{}{}", "last: {}{}", s.label(), secs), tone).on_hover_text(t("点击看启动时间线", "open Timeline")).clicked() {
                                        jump = Some(it.id.clone());
                                    }
                                }
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let (rl, tip) = if it.origin.is_some() {
                                        (t("释放", "Release"), t("不再由 LogonLoom 启动，把 Windows 原来的自启项原样打开", "stop managing and switch the original Windows entry back on"))
                                    } else {
                                        (t("删除", "Remove"), t("从编排列表里删掉（只影响 LogonLoom）", "remove from the list (LogonLoom only)"))
                                    };
                                    if ui.add(egui::Button::new(txt(rl, 13.0, TEXT2)).frame_when_inactive(false)).on_hover_text(tip).clicked() {
                                        release = Some(it.id.clone());
                                    }
                                    if ui.button(t("编辑", "Edit")).clicked() {
                                        edit = Some(it.id.clone());
                                    }
                                    ui.add_enabled_ui(it.enabled && !it.pending, |ui| {
                                        if icon_button(ui, I_PLAY, t("只启动这一项，试试就绪条件（已在运行就只检查）", "run only this item to try its conditions (only checked when it already runs)")).clicked() {
                                            run_one = Some(it.id.clone());
                                        }
                                    });
                                    if n > 1 {
                                        ui.add_enabled_ui(k + 1 < n, |ui| {
                                            if icon_button(ui, I_DOWN, t("下移", "Move down")).clicked() {
                                                moves = Some((it.id.clone(), 1));
                                            }
                                        });
                                        ui.add_enabled_ui(k > 0, |ui| {
                                            if icon_button(ui, I_UP, t("上移", "Move up")).clicked() {
                                                moves = Some((it.id.clone(), -1));
                                            }
                                        });
                                    }
                                });
                            });
                            Frame::new().inner_margin(Margin { left: 48, ..Margin::ZERO }).show(ui, |ui| ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                // Chips and plain text share one row height, so they are centred on each other.
                                ui.set_row_height(20.0);
                                if it.delay_seconds > 0 {
                                    chip(ui, &tf!("登录后 +{} 秒", "+{}s after logon", it.delay_seconds), Tone::Gray);
                                }
                                if !it.depends_on.is_empty() {
                                    let names: Vec<String> = it.depends_on.iter().map(|d| self.managed.resolve(d).map(|x| x.name.clone()).unwrap_or(d.clone())).collect();
                                    chip(ui, &tf!("等 {}", "after {}", names.join("、")), Tone::Gray);
                                }
                                for c in &it.wait_for {
                                    let s = c.to_string();
                                    chip(ui, &tf!("先等 {}", "wait {}", cond_short(&s)), Tone::Gray).on_hover_text(s);
                                }
                                for c in &it.ready_when {
                                    let s = c.to_string();
                                    chip(ui, &tf!("就绪 {}", "ready {}", cond_short(&s)), Tone::Gray).on_hover_text(s);
                                }
                                if it.auto_reclaim {
                                    chip(ui, t("防反弹", "reclaim"), Tone::Gray).on_hover_text(t("程序自己再打开 Windows 自启时，自动关掉", "switches the Windows entry off again if the program re-enables it"));
                                }
                                let src = it.origin.as_ref().map(|o| tf!("原自启：{}", "was: {}", o.source)).unwrap_or_else(|| t("自定义", "custom").into());
                                ui.label(txt(src, 12.0, TEXT3));
                                if !it.notes.trim().is_empty() {
                                    ui.label(txt(format!("· {}", it.notes.trim()), 12.0, TEXT3));
                                }
                            }));
                        });
                        if let Some((_, end)) = self.flash.as_ref().filter(|f| f.0 == it.id) {
                            ui.painter().rect_stroke(shown.response.rect.shrink(1.0), 7, Stroke::new(1.5, ACCENT.gamma_multiply(((end - now) / 1.4) as f32)), StrokeKind::Inside);
                            ui.ctx().request_repaint();
                        }
                        if focus.as_deref() == Some(it.id.as_str()) {
                            shown.response.scroll_to_me(Some(Align::Center));
                        }
                    }
                });
                ui.add_space(18.0);
            }
            if self.managed.items.is_empty() {
                ui.add(egui::Label::new(txt(t("在「全部自启项」里点某一项的 ⋯ →「交给 LogonLoom 启动」，或者点右上角「添加程序」。", "In Autostart entries use ⋯ → Take over, or Add program."), 13.0, TEXT3)).wrap());
            }
        });
        if let Some(g) = add_to {
            let mut it = ManagedItem::new("", Target { kind: TargetKind::Exe, path: String::new(), args: String::new(), work_dir: String::new(), ps_bypass: false, use_pwsh: false });
            it.group = g;
            self.editor = Some(Editor { orig: it.clone(), item: it, is_new: true, deps: String::new(), wait_for: String::new(), ready_when: String::new(), errors: vec![] });
        }
        if let Some(id) = run_one {
            self.launch(ctx, vec![id]);
        }
        if let Some(id) = jump {
            self.tab = Tab::Timeline;
            self.tl_sel = Some(id);
            self.run_idx = 0;
        }
        if let Some(id) = toggle {
            // Set to what the user saw flipped, not a blind toggle of whatever is on disk now.
            let want = !self.managed.items.iter().find(|i| i.id == id).map(|i| i.enabled).unwrap_or(true);
            self.mutate(ctx, |c| {
                let i = c.items.iter_mut().find(|i| i.id == id).ok_or(t("这一项已经不在了", "item no longer exists"))?;
                if i.pending {
                    return Err(t("接管/释放还没完成", "take-over/release in progress").into());
                }
                i.enabled = want;
                Ok(())
            });
        }
        if let Some((id, dir)) = moves {
            self.mutate(ctx, |c| {
                let g = c.items.iter().find(|i| i.id == id).map(|i| i.group).ok_or(t("这一项已经不在了", "item no longer exists"))?;
                let mut ids: Vec<(i32, String)> = c.items.iter().filter(|i| i.group == g).map(|i| (i.order, i.id.clone())).collect();
                ids.sort();
                if let Some(pos) = ids.iter().position(|x| x.1 == id) {
                    let np = pos as i32 + dir;
                    if np >= 0 && (np as usize) < ids.len() {
                        ids.swap(pos, np as usize);
                    }
                }
                for (n, (_, iid)) in ids.iter().enumerate() {
                    if let Some(i) = c.items.iter_mut().find(|i| &i.id == iid) {
                        i.order = n as i32;
                    }
                }
                Ok(())
            });
        }
        if let Some(id) = edit {
            self.open_editor(&id);
        }
        if let Some(id) = release {
            if let Some(it) = self.managed.items.iter().find(|i| i.id == id) {
                self.confirm = Some(if it.origin.is_some() {
                    Confirm {
                        title: tf!("释放「{}」？", "Release '{}'?", it.name),
                        body: t("LogonLoom 以后不再启动它，并把 Windows 里原来的自启项原样打开。正在运行的程序不受影响。", "LogonLoom stops starting it and switches the original Windows entry back on. A running program is not touched.").into(),
                        button: t("释放", "Release").into(),
                        item_id: id,
                    }
                } else {
                    Confirm {
                        title: tf!("删除「{}」？", "Remove '{}'?", it.name),
                        body: t("只是从编排列表里删掉，不会动 Windows 的自启设置，也不会关掉正在运行的程序。", "Only removes it from the list; Windows settings and running programs are not touched.").into(),
                        button: t("删除", "Remove").into(),
                        item_id: id,
                    }
                });
            }
        }
    }

    fn open_editor(&mut self, id: &str) {
        if let Some(it) = self.managed.items.iter().find(|i| i.id == id).cloned() {
            let deps = it.depends_on.iter().map(|d| self.managed.resolve(d).map(|x| x.name.clone()).unwrap_or(d.clone())).collect::<Vec<_>>().join(", ");
            self.editor = Some(Editor { wait_for: Condition::to_lines(&it.wait_for), ready_when: Condition::to_lines(&it.ready_when), deps, orig: it.clone(), item: it, is_new: false, errors: vec![] });
        }
    }

    fn confirm_window(&mut self, ctx: &egui::Context) {
        let busy = self.busy();
        let Some(c) = self.confirm.as_ref() else { return };
        let mut go = false;
        let mut cancel = false;
        let resp = egui::Modal::new(Id::new("confirm")).frame(card().corner_radius(10).inner_margin(Margin::same(22))).show(ctx, |ui| {
            ui.set_width(440.0);
            ui.label(sbt(&c.title, 16.0, TEXT));
            ui.add_space(8.0);
            ui.add(egui::Label::new(txt(&c.body, 13.0, TEXT2)).wrap());
            ui.add_space(18.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if danger_button(ui, &c.button).clicked() && !busy {
                    go = true;
                }
                if button(ui, t("取消", "Cancel")).clicked() {
                    cancel = true;
                }
            });
        });
        if go {
            let c = self.confirm.take().unwrap();
            self.change(ctx, t("正在释放…", "Releasing…"), move || takeover::release(&c.item_id));
        } else if cancel || resp.should_close() {
            self.confirm = None;
        }
    }

    fn editor_window(&mut self, ctx: &egui::Context) {
        let names: Vec<(String, String)> = self.managed.items.iter().map(|i| (i.id.clone(), i.name.clone())).collect();
        let Some(ed) = self.editor.as_mut() else { return };
        let mut save = false;
        let mut cancel = false;
        let title = if ed.is_new { t("添加程序", "Add program") } else { t("编辑", "Edit") };
        let resp = egui::Modal::new(Id::new("editor")).frame(card().corner_radius(10).inner_margin(Margin::same(22))).show(ctx, |ui| {
            ui.set_width(660.0);
            ui.label(sbt(title, 17.0, TEXT));
            ui.add_space(6.0);
            egui::ScrollArea::vertical().max_height(ctx.content_rect().height() * 0.72).show(ui, |ui| {
                let lw = 110.0;
                let row = |ui: &mut egui::Ui, label: &str, f: &mut dyn FnMut(&mut egui::Ui)| {
                    ui.horizontal(|ui| {
                        ui.allocate_ui_with_layout(vec2(lw, 26.0), Layout::left_to_right(Align::Center), |ui| {
                            ui.set_min_width(lw);
                            ui.label(txt(label, 13.0, TEXT2));
                        });
                        f(ui);
                    });
                };
                let head = |ui: &mut egui::Ui, s: &str| {
                    ui.add_space(10.0);
                    ui.label(sbt(s, 13.0, TEXT));
                    ui.add_space(2.0);
                };
                head(ui, t("程序", "Program"));
                row(ui, t("名称", "Name"), &mut |ui| {
                    ui.add(egui::TextEdit::singleline(&mut ed.item.name).desired_width(f32::INFINITY));
                });
                row(ui, t("类型", "Kind"), &mut |ui| {
                    let it = &mut ed.item;
                    let kind_label = |k: TargetKind| match k {
                        TargetKind::Exe => t("程序 (.exe)", "Program (.exe)"),
                        TargetKind::Shortcut => t("快捷方式 (.lnk)", "Shortcut (.lnk)"),
                        TargetKind::Script => t("脚本 (.ps1/.cmd/.vbs)，无窗口", "Script, hidden"),
                        TargetKind::Task => t("计划任务（适合要管理员权限的程序）", "Scheduled task (for elevated programs)"),
                    };
                    egui::ComboBox::from_id_salt("kind").width(300.0).selected_text(kind_label(it.target.kind)).show_ui(ui, |ui| {
                        for k in [TargetKind::Exe, TargetKind::Shortcut, TargetKind::Script, TargetKind::Task] {
                            ui.selectable_value(&mut it.target.kind, k, kind_label(k));
                        }
                    });
                });
                let is_task = ed.item.target.kind == TargetKind::Task;
                row(ui, if is_task { t("任务路径", "Task path") } else { t("路径", "Path") }, &mut |ui| {
                    ui.add(egui::TextEdit::singleline(&mut ed.item.target.path).desired_width(f32::INFINITY).font(egui::TextStyle::Monospace));
                });
                if !is_task {
                    row(ui, t("参数", "Arguments"), &mut |ui| {
                        ui.add(egui::TextEdit::singleline(&mut ed.item.target.args).desired_width(f32::INFINITY).font(egui::TextStyle::Monospace));
                    });
                    row(ui, t("工作目录", "Working dir"), &mut |ui| {
                        ui.add(egui::TextEdit::singleline(&mut ed.item.target.work_dir).desired_width(f32::INFINITY).font(egui::TextStyle::Monospace));
                    });
                }
                if ed.item.target.kind == TargetKind::Script {
                    row(ui, "PowerShell", &mut |ui| {
                        ui.checkbox(&mut ed.item.target.ps_bypass, "-ExecutionPolicy Bypass");
                        ui.checkbox(&mut ed.item.target.use_pwsh, t("用 pwsh 7", "use pwsh 7"));
                    });
                }
                head(ui, t("什么时候启动", "When"));
                row(ui, t("分组", "Group"), &mut |ui| {
                    let it = &mut ed.item;
                    egui::ComboBox::from_id_salt("grp").selected_text(it.group.label()).show_ui(ui, |ui| {
                        for g in Group::ALL {
                            ui.selectable_value(&mut it.group, g, g.label());
                        }
                    });
                    ui.label(txt(t("登录后", "after logon"), 13.0, TEXT2));
                    ui.add(egui::DragValue::new(&mut it.delay_seconds).range(0..=3600).suffix(t(" 秒", " s")));
                    ui.label(txt(t("最长等", "timeout"), 13.0, TEXT2));
                    ui.add(egui::DragValue::new(&mut it.timeout_seconds).range(1..=3600).suffix(t(" 秒", " s")));
                });
                row(ui, t("依赖", "Depends on"), &mut |ui| {
                    let mut on: Vec<String> = ed.deps.split([',', '，', '、']).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
                    let others: Vec<&str> = names.iter().filter(|(id, _)| *id != ed.item.id).map(|(_, n)| n.as_str()).collect();
                    if others.is_empty() && on.is_empty() {
                        ui.label(txt(t("还没有别的项目可以依赖", "no other items yet"), 12.0, TEXT3));
                        return;
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        // Names that no longer exist stay visible, so they can be taken out.
                        let gone: Vec<String> = on.iter().filter(|n| !others.iter().any(|o| o.eq_ignore_ascii_case(n))).cloned().collect();
                        for n in others.iter().map(|s| s.to_string()).chain(gone) {
                            let has = on.iter().any(|x| x.eq_ignore_ascii_case(&n));
                            if pill(ui, &n, has).clicked() {
                                if has {
                                    on.retain(|x| !x.eq_ignore_ascii_case(&n));
                                } else {
                                    on.push(n.clone());
                                }
                                ed.deps = on.join(", ");
                            }
                        }
                    });
                });
                row(ui, t("启动前先等", "Wait before"), &mut |ui| {
                    ui.add(egui::TextEdit::multiline(&mut ed.wait_for).desired_rows(2).desired_width(f32::INFINITY).font(egui::TextStyle::Monospace).hint_text("tcp 127.0.0.1:7897"));
                });
                row(ui, t("启动后算就绪", "Ready when"), &mut |ui| {
                    ui.add(egui::TextEdit::multiline(&mut ed.ready_when).desired_rows(2).desired_width(f32::INFINITY).font(egui::TextStyle::Monospace).hint_text("url https://www.gstatic.com/generate_204 proxy=http://127.0.0.1:7897 expect=204"));
                });
                ui.horizontal(|ui| {
                    ui.add_space(lw + 8.0);
                    ui.add(egui::Label::new(txt(t("条件写法：process 名字或路径 · tcp 主机:端口 [x次数] · url 网址 [proxy=http://…|socks5://…] [expect=204]", "Conditions: process <name|path> · tcp host:port [xN] · url <url> [proxy=…] [expect=…]"), 11.0, TEXT3)).wrap());
                });
                head(ui, t("其他", "Other"));
                row(ui, t("已在运行时", "If running"), &mut |ui| {
                    ui.label(txt(t("总是跳过，按这个进程判断", "always skipped; match"), 13.0, TEXT2));
                    ui.add(egui::TextEdit::singleline(&mut ed.item.running_match).desired_width(f32::INFINITY).hint_text(t("默认：程序路径", "default: program path")));
                });
                if ed.item.origin.is_some() {
                    row(ui, t("防反弹", "Reclaim"), &mut |ui| {
                        ui.checkbox(&mut ed.item.auto_reclaim, t("程序自己又打开 Windows 自启时，自动关掉（每分钟最多 3 次）", "switch the Windows entry off again if the program re-enables it (max 3/min)"));
                    });
                }
                row(ui, t("备注", "Notes"), &mut |ui| {
                    ui.add(egui::TextEdit::singleline(&mut ed.item.notes).desired_width(f32::INFINITY));
                });
            });
            for e in &ed.errors {
                ui.colored_label(DANGER, e);
            }
            ui.add_space(14.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if primary_button(ui, t("保存", "Save")).clicked() {
                    save = true;
                }
                if button(ui, t("取消", "Cancel")).clicked() {
                    cancel = true;
                }
            });
        });
        if save {
            let ed = self.editor.as_mut().unwrap();
            let (w, mut errs) = Condition::parse_lines(&ed.wait_for);
            let (r, e2) = Condition::parse_lines(&ed.ready_when);
            errs.extend(e2);
            ed.item.wait_for = w;
            ed.item.ready_when = r;
            if ed.item.name.trim().is_empty() {
                errs.push(t("请填名称", "Name is required").into());
            }
            if errs.is_empty() {
                let edited = ed.item.clone();
                let deps_text = ed.deps.clone();
                let is_new = ed.is_new;
                let orig = ed.orig.clone();
                let r = ManagedConfig::update(|m| {
                    let deps: Vec<String> = deps_text.split([',', '，', '、']).map(str::trim).filter(|s| !s.is_empty()).map(|d| m.resolve(d).map(|x| x.id.clone()).unwrap_or(d.to_string())).collect();
                    let mut item = edited.clone();
                    // Same items as before (stored by id or by name): not an edit.
                    let same = deps.len() == orig.depends_on.len() && deps.iter().zip(&orig.depends_on).all(|(a, b)| a == b || m.resolve(b).is_some_and(|x| &x.id == a));
                    if !same && deps.iter().any(|d| m.resolve(d).is_some_and(|x| x.pending)) {
                        return Err(t("所依赖的项目正在接管或释放，稍后再改", "a dependency is being taken over or released; try again later").into());
                    }
                    item.depends_on = if same { orig.depends_on.clone() } else { deps };
                    match m.items.iter_mut().find(|i| i.id == item.id) {
                        Some(x) => {
                            if x.pending {
                                return Err(t("接管/释放还没完成，稍后再改", "take-over/release in progress").into());
                            }
                            // Only what was edited here; everything else stays as it is on disk by now.
                            macro_rules! merge {
                                ($($f:ident),*) => { $(if item.$f != orig.$f { x.$f = item.$f.clone(); })* };
                            }
                            merge!(name, target, delay_seconds, timeout_seconds, depends_on, wait_for, ready_when, running_match, auto_reclaim, notes, group);
                        }
                        None if is_new => {
                            item.order = m.items.iter().filter(|i| i.group == item.group).count() as i32;
                            m.items.push(item);
                        }
                        None => return Err(t("这一项已经被释放或删除了", "this item was released or removed meanwhile").into()),
                    }
                    let errs = m.validate();
                    if errs.is_empty() { Ok(()) } else { Err(errs.join("\n")) }
                });
                match r {
                    Ok((m, ())) => {
                        self.editor = None;
                        self.managed = m;
                        self.toast(ctx, t("已保存", "Saved"), Tone::Green, None);
                        return;
                    }
                    Err(e) => errs.extend(e.lines().map(str::to_string)),
                }
            }
            self.editor.as_mut().unwrap().errors = errs;
        } else if cancel || resp.should_close() {
            self.editor = None;
        }
    }
}

// ================================================================ timeline

struct Lane {
    id: String,
    name: String,
    segs: Vec<(f64, f64, ItemState)>,
    end: f64,
    last: ItemState,
    /// It was already running, so LogonLoom did not start it (it may still have waited for readiness).
    was_running: bool,
}

fn lanes(r: &RunSummary) -> Vec<Lane> {
    let mut out: Vec<Lane> = vec![];
    let mut evs: Vec<&orchestrate::Event> = r.events.iter().collect();
    evs.sort_by(|a, b| a.offset.partial_cmp(&b.offset).unwrap_or(std::cmp::Ordering::Equal));
    for e in evs {
        let idx = match out.iter().position(|l| l.id == e.item_id) {
            Some(i) => i,
            None => {
                out.push(Lane { id: e.item_id.clone(), name: e.item_name.clone(), segs: vec![], end: e.offset, last: e.state, was_running: false });
                out.len() - 1
            }
        };
        let l = &mut out[idx];
        if let Some(s) = l.segs.last_mut() {
            s.1 = e.offset;
        }
        l.segs.push((e.offset, e.offset, e.state));
        l.end = e.offset;
        l.last = e.state;
        l.was_running |= e.state == ItemState::AlreadyRunning;
    }
    out
}

fn nice_step(max: f64) -> f64 {
    for s in [0.1, 0.2, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0] {
        if max / s <= 6.0 {
            return s;
        }
    }
    1200.0
}

/// A condition for a chip: scheme and proxy dropped (the tooltip has the full text).
fn cond_short(s: &str) -> String {
    let v: Vec<String> = s
        .split_whitespace()
        .filter(|w| !w.starts_with("proxy="))
        .map(|w| w.strip_prefix("expect=").map(|x| format!("→ {x}")).unwrap_or_else(|| w.replace("https://", "").replace("http://", "").replace("www.", "")))
        .collect();
    short(&v.join(" "), 60)
}

fn fmt_secs(s: f64) -> String {
    if s < 10.0 { format!("{s:.2} s") } else if s < 120.0 { format!("{s:.1} s") } else { format!("{:.0} s", s) }
}

fn kpi(ui: &mut egui::Ui, title: &str, value: &str, color: Color32, sub: &str) {
    card().inner_margin(Margin::symmetric(16, 12)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(txt(title, 12.0, TEXT3));
        ui.label(sbt(value, 18.0, color));
        ui.label(txt(if sub.is_empty() { " " } else { sub }, 11.0, TEXT3));
    });
}

impl App {
    fn timeline(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let arrow = self.arrow(&ctx);
        if self.runs.is_empty() {
            let has = !self.managed.items.is_empty();
            let mut go = false;
            page_header(ui, t("启动时间线", "Timeline"), "", |_| {});
            card().inner_margin(Margin::same(28)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    ui.label(sbt(t("还没有启动记录", "No runs yet"), 15.0, TEXT));
                    ui.label(txt(t("下次登录后，或在「启动编排」里点「立即按编排启动」，这里会画出每个程序什么时候启动、什么时候就绪。", "After the next logon (or Launch now), each program's start and ready times appear here."), 13.0, TEXT3));
                    ui.add_space(10.0);
                    go = button(ui, if has { t("立即按编排启动", "Launch now") } else { t("前往启动编排", "Open Orchestration") }).clicked();
                });
            });
            if go && has {
                self.launch(&ctx, vec![]);
            } else if go {
                self.tab = Tab::Managed;
            }
            return;
        }
        let label = |r: &RunSummary| format!("{} · {}", r.base_at.map(|b| b.format("%m-%d %H:%M:%S").to_string()).unwrap_or_default(), if r.base_kind == "logon" { t("登录", "logon") } else { t("手动", "manual") });
        let mut idx = self.run_idx;
        // Only for the latest run, and only items that are still managed. One that was started and then was
        // not ready in time is left out: it may well be running.
        let retry: Vec<String> = if self.run_idx == 0 {
            let started = |id: &String| self.runs[0].events.iter().any(|e| &e.item_id == id && matches!(e.state, ItemState::Started | ItemState::AlreadyRunning));
            self.runs[0].last.iter().filter(|(id, s)| s.is_bad() && !started(id) && self.managed.items.iter().any(|i| &i.id == *id && i.enabled && !i.pending)).map(|(id, _)| id.clone()).collect()
        } else {
            vec![]
        };
        let mut do_retry = false;
        let runs = &self.runs;
        page_header(ui, t("启动时间线", "Timeline"), t("从登录（或手动开始）那一刻算起", "measured from logon, or from a manual start"), |ui| {
            egui::ComboBox::from_id_salt("run").width(220.0).selected_text(label(&runs[idx])).show_ui(ui, |ui| {
                for (i, r) in runs.iter().enumerate() {
                    let bad = r.last.values().any(|s| s.is_bad());
                    let col = if bad { DANGER } else { SUCCESS };
                    ui.selectable_value(&mut idx, i, ico_txt(if bad { I_WARN } else { I_CHECK }, &label(r), 13.0, FontFamily::Proportional, if bad { col } else { TEXT }));
                }
            });
            ui.label(txt(t("哪一次", "Run"), 12.0, TEXT3));
            if !retry.is_empty() {
                do_retry = button(ui, &tf!("重试失败的 {} 项", "Retry {} failed", retry.len())).on_hover_text(t("已在运行的会跳过", "running programs are skipped")).clicked();
            }
        });
        if do_retry {
            self.launch(&ctx, retry);
        }
        if idx != self.run_idx {
            self.run_idx = idx;
            self.tl_sel = None;
        }
        let r = &self.runs[self.run_idx];
        let ls = lanes(r);
        let ok = ls.iter().filter(|l| !l.was_running && matches!(l.last, ItemState::Ready | ItemState::Started)).count();
        let running = ls.iter().filter(|l| l.was_running && matches!(l.last, ItemState::AlreadyRunning | ItemState::Ready)).count();
        let off = ls.iter().filter(|l| matches!(l.last, ItemState::Disabled | ItemState::Cancelled)).count();
        let bad = ls.iter().filter(|l| l.last.is_bad()).count();
        let pending = ls.len().saturating_sub(ok + running + off + bad);
        let total = match (r.base_at, r.finished_at) {
            (Some(b), Some(f)) => (f - b).num_milliseconds() as f64 / 1000.0,
            _ => ls.iter().map(|l| l.end).fold(0.0, f64::max),
        };

        ui.columns(4, |c| {
            let (v, col) = if bad > 0 { (tf!("{} 项出问题", "{} failed", bad), DANGER) } else if pending > 0 { (t("还在进行", "in progress").to_string(), WARNING) } else { (t("全部正常", "all good").to_string(), SUCCESS) };
            let rs = if bad > 0 { t("点下面标红的行看原因", "click a red row below").to_string() } else if pending > 0 { String::new() } else { tf!("共 {} 个程序", "{} programs", ls.len()) };
            kpi(&mut c[0], t("结果", "Result"), &v, col, &rs);
            kpi(&mut c[1], t("总耗时", "Total"), &fmt_secs(total), TEXT, t("到最后一项就绪或放弃", "until the last item settled"));
            kpi(&mut c[2], t("程序", "Programs"), &tf!("{} 启动 · {} 已在运行", "{} started · {} already running", ok, running), TEXT, &[(bad, t("失败", "failed")), (off, t("暂停或取消", "paused or cancelled"))].iter().filter(|x| x.0 > 0).map(|x| format!("{} {}", x.0, x.1)).collect::<Vec<_>>().join(" · "));
            let (tv, ts) = match (r.base_kind.as_str(), r.base_at, r.manager_started_at) {
                ("logon", Some(b), Some(m)) => (fmt_secs((m - b).num_milliseconds() as f64 / 1000.0), tf!("{} 登录", "logon at {}", b.format("%H:%M:%S"))),
                (_, Some(b), _) => (t("手动", "manual").to_string(), b.format("%m-%d %H:%M:%S").to_string()),
                _ => ("—".into(), String::new()),
            };
            kpi(&mut c[3], if r.base_kind == "logon" { t("登录 → LogonLoom 接手", "Logon → LogonLoom") } else { t("触发方式", "Trigger") }, &tv, TEXT, &ts);
        });
        ui.add_space(14.0);

        // Gantt
        let max_t = ls.iter().map(|l| l.end).fold(0.0, f64::max).max(0.5) * 1.06;
        let step = nice_step(max_t);
        let axis = (max_t / step).ceil() * step;
        let mut sel = self.tl_sel.clone();
        if arrow != 0 && !ls.is_empty() {
            let i = match sel.as_ref().and_then(|s| ls.iter().position(|l| &l.id == s)) {
                Some(p) => (p as i32 + arrow).clamp(0, ls.len() as i32 - 1),
                None => 0,
            };
            sel = Some(ls[i as usize].id.clone());
        }
        card().inner_margin(Margin::symmetric(16, 12)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let w = ui.available_width();
            let (name_w, res_w) = (170.0, 196.0);
            let (ax, _) = ui.allocate_exact_size(vec2(w, 22.0), Sense::hover());
            let x0 = ax.left() + name_w;
            let bw = (w - name_w - res_w).max(80.0);
            let xof = |s: f64| x0 + (s / axis) as f32 * bw;
            let p = ui.painter().clone();
            let mut tk = 0.0;
            while tk <= axis + 1e-9 {
                p.text(egui::pos2(xof(tk), ax.center().y), Align2::CENTER_CENTER, if step < 1.0 { format!("{tk:.1}s") } else { format!("{tk:.0}s") }, FontId::new(11.0, FontFamily::Monospace), TEXT3);
                tk += step;
            }
            ui.spacing_mut().item_spacing.y = 0.0;
            let top = ui.cursor().top();
            // Grid first, so bars and markers sit on top of it.
            let bottom = top + 38.0 * ls.len() as f32;
            p.vline(x0, top..=bottom, Stroke::new(1.0, BORDER_STRONG));
            // When LogonLoom itself was running: explains the empty stretch before the first launch.
            if let (true, Some(b), Some(m)) = (r.base_kind == "logon", r.base_at, r.manager_started_at) {
                let s = (m - b).num_milliseconds() as f64 / 1000.0;
                if s > 0.0 && s < axis {
                    p.vline(xof(s), top - 4.0..=bottom, Stroke::new(1.0, ACCENT.gamma_multiply(0.55)));
                    let near_zero = xof(s) - x0 < 26.0;
                    p.text(egui::pos2(xof(s) + if near_zero { 14.0 } else { 0.0 }, ax.center().y), if near_zero { Align2::LEFT_CENTER } else { Align2::CENTER_CENTER }, t("接手", "start"), FontId::new(11.0, FontFamily::Proportional), ACCENT);
                }
            }
            let mut tk = step;
            while tk <= axis + 1e-9 {
                p.vline(xof(tk), top..=bottom, Stroke::new(1.0, pal::c(0x1E232C)));
                tk += step;
            }
            for l in &ls {
                let (rect, resp) = ui.allocate_exact_size(vec2(w, 38.0), Sense::click());
                let is_sel = sel.as_deref() == Some(l.id.as_str());
                if is_sel {
                    p.rect_filled(rect, 6, SELECTED);
                } else if resp.hovered() {
                    p.rect_filled(rect, 6, HOVER);
                }
                p.text(rect.left_center() + vec2(8.0, 0.0), Align2::LEFT_CENTER, short(&l.name, 18), FontId::new(13.0, semibold()), TEXT);
                let cy = rect.center().y;
                p.line_segment([egui::pos2(x0, cy), egui::pos2(x0 + bw, cy)], Stroke::new(1.0, BORDER));
                for (a, b, s) in &l.segs {
                    if b <= a {
                        continue;
                    }
                    let col = match s {
                        ItemState::WaitingReady => WARNING,
                        ItemState::Launching | ItemState::Started => ACCENT,
                        _ => TEXT3,
                    };
                    let r = Rect::from_min_max(egui::pos2(xof(*a), cy - 5.0), egui::pos2(xof(*b).max(xof(*a) + 3.0), cy + 5.0));
                    p.rect_filled(r, 3, col.gamma_multiply(0.85));
                }
                p.circle_filled(egui::pos2(xof(l.end), cy), 5.0, state_tone(l.last).solid());
                paint_chip(&p, egui::pos2(rect.right() - res_w + 14.0, cy), l.last.label(), state_tone(l.last));
                p.text(rect.right_center() - vec2(8.0, 0.0), Align2::RIGHT_CENTER, fmt_secs(l.end), FontId::new(12.0, FontFamily::Monospace), TEXT2);
                let resp = resp.on_hover_ui(|ui| {
                    ui.label(sbt(&l.name, 13.0, TEXT));
                    for (a, b, s) in l.segs.iter().filter(|x| x.1 > x.0) {
                        ui.label(RichText::new(format!("{a:.2}–{b:.2}s  {}  ({:.2}s)", s.label(), b - a)).color(TEXT2));
                    }
                });
                if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    sel = if is_sel { None } else { Some(l.id.clone()) };
                }
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.add_space(name_w - ui.spacing().item_spacing.x);
                for (c, s) in [(TEXT3, t("等待延迟 / 依赖 / 条件", "waiting")), (ACCENT, t("启动中", "starting")), (WARNING, t("等待就绪", "waiting until ready"))] {
                    let (r, _) = ui.allocate_exact_size(vec2(14.0, 8.0), Sense::hover());
                    ui.painter().rect_filled(r, 2, c.gamma_multiply(0.85));
                    ui.label(txt(s, 11.0, TEXT3));
                    ui.add_space(8.0);
                }
                for (c, s) in [(SUCCESS, t("已就绪", "ready")), (DANGER, t("失败", "failed"))] {
                    let (r, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                    ui.painter().circle_filled(r.center(), 4.5, c);
                    ui.label(txt(s, 11.0, TEXT3));
                    ui.add_space(8.0);
                }
            });
        });
        self.tl_sel = sel.clone();
        let mut copied = false;
        let mut edit: Option<String> = None;
        let mut open_item: Option<String> = None;
        ui.add_space(14.0);

        let title = match sel.as_ref().and_then(|id| ls.iter().find(|l| &l.id == id)) {
            Some(l) => tf!("事件 · {}", "Events · {}", l.name),
            None => t("全部事件", "All events").to_string(),
        };
        ui.horizontal(|ui| {
            section_title(ui, &title, if sel.is_some() { t("再点一次上面的行可看全部", "click the row again to show all") } else { t("点上面某一行只看它", "click a row above to filter") });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if let Some(id) = sel.as_ref().filter(|s| self.managed.items.iter().any(|i| &i.id == *s)) {
                    if button(ui, t("编辑这一项…", "Edit item…")).clicked() {
                        edit = Some(id.clone());
                    }
                    if button(ui, t("在编排中查看", "Show in Orchestration")).clicked() {
                        open_item = Some(id.clone());
                    }
                }
                if button(ui, t("复制日志", "Copy log")).clicked() {
                    let log: Vec<String> = r.events.iter().filter(|e| sel.as_ref().is_none_or(|s| s == &e.item_id)).map(|e| format!("+{:.2}s  {}  {}  {}", e.offset, e.item_name, e.state.label(), e.detail)).collect();
                    ui.ctx().copy_text(log.join("\n"));
                    copied = true;
                }
            });
        });
        // Same table as the other pages: every cell centred on its row, long details wrap and grow the row.
        let widths = [70.0, 150.0, 112.0, 0.0, 26.0];
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            header_row(ui, &widths, &[t("时间", "Time"), t("程序", "Program"), t("状态", "State"), t("详情", "Details"), ""]);
            egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for e in r.events.iter().filter(|e| sel.as_ref().is_none_or(|s| s == &e.item_id)) {
                    let d = format!("{}{}", e.detail, e.pid.map(|p| format!("  (pid {p})")).unwrap_or_default());
                    let col = if e.state.is_bad() { pal::c(0xFCA5A5) } else { TEXT2 };
                    let probe = split(Rect::from_min_size(ui.cursor().min, vec2(ui.available_width(), 32.0)), &widths);
                    let g = ui.painter().layout(d.clone(), FontId::new(12.0, FontFamily::Monospace), col, probe[3].width());
                    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), (g.size().y + 14.0).max(32.0)), Sense::hover());
                    let c = split(rect, &widths);
                    let p = ui.painter();
                    p.hline(rect.x_range(), rect.bottom() - 0.5, Stroke::new(1.0, pal::c(0x1E232C)));
                    p.text(c[0].left_center(), Align2::LEFT_CENTER, format!("+{:.2} s", e.offset), FontId::new(12.0, FontFamily::Monospace), TEXT2);
                    p.text(c[1].left_center(), Align2::LEFT_CENTER, short(&e.item_name, 18), FontId::new(13.0, FontFamily::Proportional), TEXT);
                    paint_chip(p, c[2].left_center(), e.state.label(), state_tone(e.state));
                    p.galley(c[3].left_center() - vec2(0.0, g.size().y / 2.0), g, col);
                    if e.state.is_bad() {
                        cell(ui, c[4], |ui| {
                            if icon_button(ui, I_COPY, t("复制", "Copy")).clicked() {
                                ui.ctx().copy_text(d.clone());
                                copied = true;
                            }
                        });
                    }
                }
            });
        });
        if let Some(id) = edit {
            self.open_editor(&id);
        }
        if let Some(id) = open_item {
            self.focus_item = Some(id);
            self.tab = Tab::Managed;
        }
        if copied {
            let ctx = ui.ctx().clone();
            self.toast(&ctx, t("已复制", "Copied"), Tone::Green, None);
        }
    }
}

// ================================================================ history

impl App {
    fn history_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut only = self.hist_undoable;
        let undoable = |r: &changes::Record| r.status == Status::Completed && matches!(r.action, Action::Disable | Action::Enable | Action::AutoReclaim);
        let n_undo = self.history.iter().filter(|r| undoable(r)).count();
        page_header(ui, t("修改记录", "History"), t("每次改动先记下来再动手；能撤销的都可以撤销", "every change is journaled first; most can be undone"), |ui| {
            if pill(ui, &tf!("可撤销  {}", "Undoable  {}", n_undo), only).clicked() {
                only = true;
            }
            if pill(ui, &tf!("全部  {}", "All  {}", self.history.len()), !only).clicked() {
                only = false;
            }
        });
        self.hist_undoable = only;
        let list: Vec<&changes::Record> = self.history.iter().filter(|r| !only || undoable(r)).collect();
        if list.is_empty() {
            let filtered = !self.history.is_empty();
            card().inner_margin(Margin::same(28)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    if filtered {
                        ui.label(sbt(t("当前没有可撤销的记录", "Nothing to undo"), 15.0, TEXT));
                        ui.add_space(8.0);
                        if button(ui, t("显示全部", "Show all")).clicked() {
                            self.hist_undoable = false;
                        }
                        return;
                    }
                    ui.label(sbt(t("还没有修改", "No changes yet"), 15.0, TEXT));
                    ui.label(txt(t("在「全部自启项」里开关某一项，或把它交给 LogonLoom，记录会出现在这里。", "Switching an entry or taking one over shows up here."), 13.0, TEXT3));
                });
            });
            return;
        }
        let mut undo: Option<String> = None;
        let mut open = self.hist_open.clone();
        let mut copied = false;
        let mut go: Option<String> = None;
        let widths = [130.0, 0.0, 86.0, 250.0, 76.0, 70.0];
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            header_row(ui, &widths, &[t("时间", "Time"), t("项目", "Entry"), t("操作", "Action"), t("变化", "Change"), t("结果", "Result"), ""]);
            egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for r in list {
                    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 38.0), Sense::click());
                    let is_open = open.as_deref() == Some(r.op_id.as_str());
                    if ui.rect_contains_pointer(rect) {
                        ui.painter().rect_filled(rect, 0, HOVER);
                    }
                    ui.painter().hline(rect.x_range(), rect.bottom() - 0.5, Stroke::new(1.0, pal::c(0x1E232C)));
                    let faded = r.status == Status::Undone;
                    let c = split(rect, &widths);
                    ui.painter().text(c[0].left_center(), Align2::LEFT_CENTER, if is_open { I_CHEV_D } else { I_CHEV_R }, FontId::new(10.0, icons()), TEXT3);
                    ui.painter().text(c[0].left_center() + vec2(18.0, 0.0), Align2::LEFT_CENTER, r.at.format("%m-%d %H:%M"), FontId::new(12.0, FontFamily::Monospace), TEXT2);
                    cell(ui, c[1], |ui| {
                        ui.add(egui::Label::new(txt(&r.entry_name, 13.0, if faded { TEXT3 } else { TEXT })).truncate());
                        ui.add(egui::Label::new(txt(format!("· {}", r.source), 11.0, TEXT3)).truncate());
                    });
                    cell(ui, c[2], |ui| {
                        let (s, tone) = match r.action {
                            Action::Disable => (t("停用", "disable"), Tone::Gray),
                            Action::Enable => (t("启用", "enable"), Tone::Gray),
                            Action::TakeOver => (t("接管", "take over"), Tone::Blue),
                            Action::Release => (t("释放", "release"), Tone::Blue),
                            Action::AutoReclaim => (t("自动收回", "reclaim"), Tone::Yellow),
                            Action::Undo => (t("撤销", "undo"), Tone::Gray),
                        };
                        chip(ui, s, tone);
                    });
                    cell(ui, c[3], |ui| {
                        let st = |on: bool| if on { t("开", "on") } else { t("关", "off") };
                        let (b, a) = (r.before.is_enabled(), r.after.is_enabled());
                        ui.label(txt(tf!("{} → {}", "{} → {}", st(b), st(a)), 13.0, if faded { TEXT3 } else { TEXT2 }));
                        if r.action == Action::TakeOver {
                            ui.label(txt(t("改由 LogonLoom 启动", "now started by LogonLoom"), 11.0, TEXT3));
                        }
                    });
                    cell(ui, c[4], |ui| {
                        let (s, tone) = match r.status {
                            Status::Completed => (t("完成", "done"), Tone::Green),
                            Status::Pending => (t("未完成", "pending"), Tone::Yellow),
                            Status::Failed => (t("失败", "failed"), Tone::Red),
                            Status::Undone => (t("已撤销", "undone"), Tone::Gray),
                            Status::Conflict => (t("冲突", "conflict"), Tone::Red),
                        };
                        let resp = chip(ui, s, tone);
                        if !r.error.is_empty() {
                            resp.on_hover_text(&r.error);
                        }
                    });
                    cell(ui, c[5], |ui| {
                        if undoable(r) && ui.small_button(t("撤销", "Undo")).clicked() {
                            undo = Some(r.op_id.clone());
                        }
                        // A take-over is not undone here but released over there.
                        if let Some(id) = r.managed_item.as_ref().filter(|id| r.action == Action::TakeOver && self.managed.items.iter().any(|i| &i.id == *id)) {
                            if ui.small_button(t("查看编排", "Show")).on_hover_text(t("在「启动编排」里可以释放它", "release it in Orchestration")).clicked() {
                                go = Some(id.clone());
                            }
                        }
                    });
                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        open = if is_open { None } else { Some(r.op_id.clone()) };
                    }
                    if is_open {
                        Frame::new().fill(BG).inner_margin(Margin::symmetric(16, 10)).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 4.0;
                            let d = format!("{}\n{}\n→ {}", r.entry_id, r.before.describe(), r.after.describe());
                            ui.add(egui::Label::new(RichText::new(&d).monospace().color(TEXT2)).wrap().selectable(true));
                            for (s, c) in [(&r.note, TEXT3), (&r.error, DANGER)] {
                                if !s.is_empty() {
                                    ui.add(egui::Label::new(txt(s, 12.0, c)).wrap().selectable(true));
                                }
                            }
                            if ui.small_button(t("复制细节", "Copy details")).clicked() {
                                ui.ctx().copy_text(d);
                                copied = true;
                            }
                        });
                    }
                }
            });
        });
        self.hist_open = open;
        if let Some(id) = go {
            self.focus_item = Some(id);
            self.tab = Tab::Managed;
        }
        if copied {
            self.toast(ctx, t("已复制", "Copied"), Tone::Green, None);
        }
        if let Some(op) = undo {
            self.change(ctx, t("正在撤销…", "Undoing…"), move || changes::undo(&op));
        }
    }
}

// ================================================================ settings

fn setting_row(ui: &mut egui::Ui, title: &str, desc: &str, right: impl FnOnce(&mut egui::Ui)) {
    let mono = desc.contains(":\\") && !desc.contains(' ');
    Frame::new().inner_margin(Margin::symmetric(16, 12)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(txt(title, 13.0, TEXT));
                if !desc.is_empty() {
                    let d = if mono { RichText::new(desc).monospace().color(TEXT3) } else { txt(desc, 12.0, TEXT3) };
                    ui.add(egui::Label::new(d).wrap());
                }
            });
            ui.with_layout(Layout::right_to_left(Align::Center), right);
        });
    });
}

fn divider(ui: &mut egui::Ui) {
    let r = ui.available_rect_before_wrap();
    ui.painter().hline(r.x_range(), r.top(), Stroke::new(1.0, BORDER));
}

impl App {
    fn settings(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        page_header(ui, t("设置", "Settings"), t("登录任务、通知、语言和本地数据", "Logon task, notifications, language and local data"), |_| {});
        let mut task_toggle: Option<bool> = None;
        let mut repair = false;
        let mut lang_changed = false;
        let mut notify_changed = false;
        let mut copied = false;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.set_max_width(720.0);
            section_title(ui, t("启动与守护", "Startup"), "");
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                setting_row(ui, t("登录时启动 LogonLoom", "Start LogonLoom at logon"), t("创建普通权限、没有延迟的登录计划任务 \\LogonLoom，用来执行启动编排", "a normal-privilege logon task \\LogonLoom with no delay runs the orchestration"), |ui| {
                    if switch(ui, self.task_installed, self.task_known).clicked() {
                        task_toggle = Some(!self.task_installed);
                    }
                });
                if let Some(p) = &self.task_problem {
                    let (bg, _, fg) = Tone::Red.colors();
                    Frame::new().fill(bg).inner_margin(Margin::symmetric(16, 12)).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(ico(I_WARN, 15.0, DANGER));
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 2.0;
                                ui.label(sbt(t("登录任务有问题", "Logon task problem"), 13.0, fg));
                                ui.add(egui::Label::new(txt(p, 12.0, TEXT2)).wrap());
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if primary_button(ui, t("修复", "Repair")).clicked() {
                                    repair = true;
                                }
                            });
                        });
                    });
                }
                divider(ui);
                setting_row(ui, t("发现新的自启项时通知我", "Notify me about new autostart entries"), t("托盘程序看到新增或被改动的自启项时，弹出系统通知", "the tray shows a notification when entries appear or change"), |ui| {
                    if switch(ui, self.cfg.notify_new_entries, true).clicked() {
                        self.cfg.notify_new_entries = !self.cfg.notify_new_entries;
                        notify_changed = true;
                    }
                });
            });
            ui.add_space(18.0);
            section_title(ui, t("界面", "Interface"), "");
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                setting_row(ui, "界面语言 / Language", t("立即生效", "Applies immediately"), |ui| {
                    for (en, name) in [(true, "English"), (false, "简体中文")] {
                        if pill(ui, name, self.cfg.english == en).clicked() && self.cfg.english != en {
                            self.cfg.english = en;
                            lang_changed = true;
                        }
                    }
                });
            });
            ui.add_space(18.0);
            section_title(ui, t("数据", "Data"), "");
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                let root = paths::root().display().to_string();
                setting_row(ui, t("数据目录", "Data folder"), &root, |ui| {
                    if ui.button(t("打开", "Open")).clicked() {
                        let _ = std::process::Command::new("explorer.exe").arg(paths::root()).spawn();
                    }
                    if icon_button(ui, I_COPY, t("复制路径", "Copy path")).clicked() {
                        ui.ctx().copy_text(root.clone());
                        copied = true;
                    }
                });
                divider(ui);
                let exe = paths::exe().display().to_string();
                setting_row(ui, t("程序位置", "Program"), &exe, |ui| {
                    if ui.button(t("打开", "Open")).clicked() {
                        use std::os::windows::process::CommandExt;
                        let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{exe}\"")).spawn();
                    }
                    if icon_button(ui, I_COPY, t("复制路径", "Copy path")).clicked() {
                        ui.ctx().copy_text(exe.clone());
                        copied = true;
                    }
                });
            });
            ui.add_space(18.0);
            section_title(ui, t("关于", "About"), "");
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                setting_row(ui, &format!("LogonLoom {}", crate::VERSION), t("参考并致谢：StartQueue、TidyWindow、Windows Startup App Manager、WinStart 等开源项目，详见 ACKNOWLEDGMENTS.md。MIT 许可。", "Thanks to StartQueue, TidyWindow, Windows Startup App Manager, WinStart and others (ACKNOWLEDGMENTS.md). MIT licence."), |_| {});
            });
        });
        if copied {
            self.toast(ctx, t("已复制路径", "Path copied"), Tone::Green, None);
        }
        if notify_changed || lang_changed {
            let (n, en) = (self.cfg.notify_new_entries, self.cfg.english);
            self.set_cfg(ctx, |c| {
                if notify_changed {
                    c.notify_new_entries = n;
                }
                if lang_changed {
                    c.english = en;
                }
            });
        }
        if let Some(on) = task_toggle {
            self.change(ctx, t("正在修改登录任务…", "Changing the logon task…"), move || {
                if on { takeover::install_self_task() } else { takeover::uninstall_self_task(false) }?;
                Ok((if on { t("已创建登录任务", "Logon task created") } else { t("已删除登录任务", "Logon task removed") }).into())
            });
        }
        if repair {
            self.change(ctx, t("正在修复登录任务…", "Repairing the logon task…"), || takeover::install_self_task().map(|_| t("已修复", "Repaired").into()));
        }
    }
}

// ---------------------------------------------------------------- self screenshots (`--ui --shot <dir>`)

struct Shot {
    dir: std::path::PathBuf,
    idx: usize,
    frames: u32,
    waiting: bool,
}

const SHOT_TABS: [(Tab, &str); 5] = [(Tab::Inventory, "1-inventory"), (Tab::Managed, "2-orchestration"), (Tab::Timeline, "3-timeline"), (Tab::History, "4-history"), (Tab::Settings, "5-settings")];

impl App {
    fn shot_step(&mut self, ctx: &egui::Context) {
        if self.shot.as_ref().is_none_or(|s| s.idx >= SHOT_TABS.len()) {
            return;
        }
        let img = ctx.input(|i| i.raw.events.iter().find_map(|e| if let egui::Event::Screenshot { image, .. } = e { Some(image.clone()) } else { None }));
        let scanning = self.scan_rx.is_some();
        let s = self.shot.as_mut().unwrap();
        if let Some(img) = img {
            let rgba: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_srgba_unmultiplied()).collect();
            let _ = std::fs::create_dir_all(&s.dir);
            let _ = crate::shot::write_png(&s.dir.join(format!("{}.png", SHOT_TABS[s.idx].1)), img.size[0], img.size[1], &rgba);
            s.idx += 1;
            s.frames = 0;
            s.waiting = false;
            if s.idx >= SHOT_TABS.len() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
        } else if !s.waiting {
            s.frames += 1;
            if s.frames > 15 && !scanning {
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
                s.waiting = true;
            }
        }
        self.tab = SHOT_TABS[s.idx].0;
        ctx.request_repaint();
    }
}
