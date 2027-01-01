//! Management window (egui), its own short-lived process: `logonloom --ui`.
//!
//! Look: neutral surfaces with one plum accent, light and dark after Windows, grouped lists, state as a small
//! mark plus text, toasts with undo. Rules in docs/UI.md.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{channel, Receiver};

use eframe::egui::{self, vec2, Align, Align2, Color32, FontFamily, FontId, Frame, Id, Layout, Margin, Rect, RichText, Sense, Stroke, StrokeKind, UiBuilder};

use crate::changes::{self, Action, Status};
use crate::apps;
use crate::core::{self, paths, t, AppConfig};
use crate::inventory::{FileState, Health, NativeState, ScanResult, SourceKind, StartupEntry, Tier};
use crate::limits::{self, CpuAffinity, CpuPriority, CpuTopology, IoPriority, LimitPreset, ResourceLimits, SaveLimitAction, SaveToastKind};
use crate::orchestrate::{self, Condition, Group, ItemState, ManagedConfig, ManagedItem, RunSummary, Target, TargetKind};
use crate::scripts::{self, Report, Script, State};
use crate::takeover;
use crate::tf;
use crate::update;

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
static WRITER: std::sync::Mutex<Vec<std::thread::JoinHandle<()>>> = std::sync::Mutex::new(vec![]);
/// The update that runs, if any: while it only downloads, closing the window does not wait for it.
static UPDATE: std::sync::Mutex<Option<(std::thread::ThreadId, std::sync::Arc<update::Progress>)>> = std::sync::Mutex::new(None);

/// Bring the open management window to the front; false when there is none.
pub fn show_existing() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW};
    use windows::core::PCWSTR;
    // winit's window class: an Explorer folder called LogonLoom does not count.
    let (class, title) = (core::wide("Window Class"), core::wide("LogonLoom"));
    unsafe {
        let Ok(h) = FindWindowW(PCWSTR(class.as_ptr()), PCWSTR(title.as_ptr())) else { return false };
        let _ = ShowWindow(h, if IsIconic(h).as_bool() { SW_RESTORE } else { SW_SHOW });
        let _ = SetForegroundWindow(h);
    }
    true
}

/// A note left on the window for when it comes to the front: where to go.
const GO: windows::core::PCWSTR = windows::core::w!("LogonLoom.Go");
pub const GO_TIMELINE: usize = 1;
pub const GO_UPDATE: usize = 2;
pub const GO_SCRIPTS: usize = 3;

/// From the tray: bring the open window to the front, at one of the places above (0 = as it is).
pub fn show_existing_at(go: usize) -> bool {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, SetPropW};
    let (class, title) = (core::wide("Window Class"), core::wide("LogonLoom"));
    unsafe {
        if go != 0 && let Ok(h) = FindWindowW(windows::core::PCWSTR(class.as_ptr()), windows::core::PCWSTR(title.as_ptr())) {
            let _ = SetPropW(h, GO, Some(HANDLE(go as _)));
        }
    }
    show_existing()
}

fn asked_for() -> usize {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::RemovePropW;
    let h = WINDOW.load(std::sync::atomic::Ordering::Relaxed);
    if h == 0 { 0 } else { unsafe { RemovePropW(HWND(h as _), GO) }.map_or(0, |x| x.0 as usize) }
}

/// Only one management window: a second `--ui` brings the first to the front instead.
fn single_instance() -> bool {
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;
    let name = core::wide(&core::own_name("Local\\LogonLoom.UI"));
    unsafe {
        let Ok(m) = CreateMutexW(None, true, windows::core::PCWSTR(name.as_ptr())) else { return true };
        if GetLastError() == ERROR_ALREADY_EXISTS {
            show_existing();
            return false;
        }
        let _keep = m; // HANDLE has no Drop: held until the process exits.
    }
    true
}

#[derive(Default)]
pub struct Options {
    /// Take a screenshot of every page into this folder and quit.
    pub shot: Option<std::path::PathBuf>,
    /// light | dark; otherwise as Windows is set.
    pub theme: Option<String>,
    /// e.g. 860x480
    pub size: Option<String>,
    pub tab: Option<String>,
    /// Self-test: act out this script with made-up clicks and keys, on the data in this folder only.
    pub play: Option<(String, String)>,
    /// Takes over from the window of this process, which is closing after an update.
    pub after: Option<u32>,
    /// Self-pictures are solid (a picture has no desktop behind it) unless asked otherwise.
    pub glass: bool,
}

/// Windows 11 22H2 draws the window material; before that, or with transparency effects off, colours are solid.
fn glass_available() -> bool {
    use winreg::{RegKey, enums::*};
    let build = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion").and_then(|k| k.get_value::<String, _>("CurrentBuildNumber")).ok().and_then(|s| s.parse::<u32>().ok()).unwrap_or(0);
    let on = RegKey::predef(HKEY_CURRENT_USER).open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize").and_then(|k| k.get_value::<u32, _>("EnableTransparency")).unwrap_or(1);
    build >= 22621 && on != 0
}

static WINDOW: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// The material has a light and a dark version of its own.
fn material_follows(dark: bool) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
    let h = WINDOW.load(std::sync::atomic::Ordering::Relaxed);
    if h != 0 {
        let on = dark as i32;
        unsafe {
            let _ = DwmSetWindowAttribute(HWND(h as *mut _), DWMWA_USE_IMMERSIVE_DARK_MODE, &on as *const _ as *const _, 4);
        }
    }
}

/// Mica behind the whole window, title bar included: the desktop's tint, no live blur to pay for.
fn set_material() {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{DWMSBT_MAINWINDOW, DWMWA_SYSTEMBACKDROP_TYPE, DwmExtendFrameIntoClientArea, DwmSetWindowAttribute};
    use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject, InvalidateRect};
    use windows::Win32::UI::Controls::MARGINS;
    use windows::Win32::UI::WindowsAndMessaging::{GCLP_HBRBACKGROUND, SetClassLongPtrW};
    let hwnd = HWND(WINDOW.load(std::sync::atomic::Ordering::Relaxed) as *mut _);
    if hwnd.is_invalid() {
        return;
    }
    unsafe {
        let _ = DwmExtendFrameIntoClientArea(hwnd, &MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 });
        // Windows fills a fresh window white; black is what it treats as see-through.
        SetClassLongPtrW(hwnd, GCLP_HBRBACKGROUND, GetStockObject(BLACK_BRUSH).0 as isize);
        let _ = InvalidateRect(Some(hwnd), None, true);
        let kind = DWMSBT_MAINWINDOW;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE, &kind as *const _ as *const _, 4);
    }
}

static STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

pub fn run(opt: Options) {
    let _ = STARTED.set(std::time::Instant::now());
    if let Some((_, root)) = &opt.play {
        paths::set_root(root.into());
    }
    if let Some(pid) = opt.after {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
                WaitForSingleObject(h, 15_000);
                let _ = CloseHandle(h);
            }
        }
    }
    if opt.shot.is_none() && opt.play.is_none() && !single_instance() {
        return;
    }
    let size = opt.size.as_ref().and_then(|s| s.split_once('x')).and_then(|(w, h)| Some([w.parse().ok()?, h.parse().ok()?])).unwrap_or(if opt.shot.is_some() { [1280.0, 800.0] } else { [1180.0, 760.0] });
    let glass = glass_available() && (opt.glass || (opt.shot.is_none() && opt.play.is_none()));
    pal::set_glass(glass);
    let mut gpu = eframe::WgpuConfiguration::default();
    if glass && let eframe::egui_wgpu::WgpuSetup::CreateNew(s) = &mut gpu.wgpu_setup {
        // The one way to a see-through window that every Windows 11 driver has.
        s.instance_descriptor.backends = eframe::wgpu::Backends::DX12;
        s.instance_descriptor.backend_options.dx12.presentation_system = eframe::wgpu::Dx12SwapchainKind::DxgiFromVisual;
    }
    let opts = eframe::NativeOptions {
        wgpu_options: gpu,
        viewport: egui::ViewportBuilder::default().with_transparent(glass).with_icon(egui::IconData { rgba: crate::icon::render(64, false), width: 64, height: 64 }).with_title("LogonLoom").with_inner_size(size).with_min_inner_size([860.0, 480.0]),
        ..Default::default()
    };
    if let Err(e) = eframe::run_native("LogonLoom", opts, Box::new(move |cc| {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if let Ok(RawWindowHandle::Win32(h)) = cc.window_handle().map(|h| h.as_raw()) {
            WINDOW.store(h.hwnd.get(), std::sync::atomic::Ordering::Relaxed);
        }
        if glass {
            set_material();
        }
        Ok(Box::new(App::new(&cc.egui_ctx, opt)))
    })) {
        core::log(format!("ui failed: {e}"));
    }
    let w = std::mem::take(&mut *WRITER.lock().unwrap());
    let update = UPDATE.lock().unwrap().take();
    let only_loads = |w: &std::thread::JoinHandle<()>| update.as_ref().is_some_and(|(id, p)| *id == w.thread().id() && p.cancel.load(std::sync::atomic::Ordering::SeqCst) && !p.installing.load(std::sync::atomic::Ordering::SeqCst));
    while w.iter().any(|w| !w.is_finished() && !only_loads(w)) {
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
}

// ================================================================ look

/// Every colour has a light and a dark value; the window follows the system setting.
#[allow(non_snake_case)]
mod pal {
    use eframe::egui::Color32;
    use std::sync::atomic::{AtomicBool, Ordering};
    static DARK: AtomicBool = AtomicBool::new(true);
    pub fn set_dark(d: bool) {
        DARK.store(d, Ordering::Relaxed);
    }
    pub fn is_dark() -> bool {
        DARK.load(Ordering::Relaxed)
    }
    static GLASS: AtomicBool = AtomicBool::new(false);
    pub fn set_glass(g: bool) {
        GLASS.store(g, Ordering::Relaxed);
    }
    pub fn is_glass() -> bool {
        GLASS.load(Ordering::Relaxed)
    }
    /// On the window material, surfaces are thin layers of white or black (colour, opacity) instead of solid.
    macro_rules! layers {
        ($($(#[$m:meta])* $n:ident $l:literal $d:literal, $gl:literal $la:literal $gd:literal $da:literal;)*) => { $($(#[$m])* pub fn $n() -> Color32 {
            if !is_glass() { return c($l, $d); }
            let (h, a) = if is_dark() { ($gd as u32, $da) } else { ($gl as u32, $la) };
            Color32::from_rgba_unmultiplied((h >> 16) as u8, (h >> 8) as u8, h as u8, a)
        })* };
    }
    layers! {
        /// The content pane; the sidebar and title bar are the bare material.
        BG 0xF5F5F7 0x161618, 0xFFFFFF 110 0x000000 46;
        SIDEBAR 0xEDEDEF 0x1C1C1F, 0xFFFFFF 0 0xFFFFFF 0;
        SURFACE 0xFFFFFF 0x212124, 0xFFFFFF 190 0xFFFFFF 14;
        RAISED 0xE9E9ED 0x2C2C30, 0x000000 15 0xFFFFFF 18;
        HOVER 0xEFEFF3 0x27272B, 0x000000 10 0xFFFFFF 11;
        SELECTED 0xF3E7EF 0x36262F, 0x7E3B6B 28 0xD494C2 36;
        BORDER 0xE0E0E5 0x2E2E33, 0x000000 20 0xFFFFFF 20;
        FIELD 0xFFFFFF 0x1A1A1C, 0xFFFFFF 200 0x000000 70;
        BTN_HOVER 0xDEDEE4 0x37373C, 0x000000 26 0xFFFFFF 30;
        BTN_ACTIVE 0xD3D3DB 0x43434B, 0x000000 38 0xFFFFFF 42;
    }
    /// (light, dark)
    pub fn c(light: u32, dark: u32) -> Color32 {
        let h = if DARK.load(Ordering::Relaxed) { dark } else { light };
        Color32::from_rgb((h >> 16) as u8, (h >> 8) as u8, h as u8)
    }
    macro_rules! roles {
        ($($(#[$m:meta])* $n:ident $l:literal $d:literal;)*) => { $($(#[$m])* pub fn $n() -> Color32 { c($l, $d) })* };
    }
    roles! {
        /// Menus, dialogs and notices: always solid, whatever is under them.
        POPUP 0xFFFFFF 0x262629;
        BORDER_STRONG 0xC7C7D0 0x43434B;
        /// The outline that is all there is to see of a control: an empty box, a switch that is off. 3:1 at least.
        OUTLINE 0x85858F 0x85858F;
        TEXT 0x1D1D1F 0xF2F2F5;
        TEXT2 0x484850 0xB4B4BC;
        TEXT3 0x65656E 0x90909A;
        /// Plum: green, amber and red are states, so the brand colour is none of them.
        ACCENT 0x7E3B6B 0xD494C2;
        ACCENT_FILL 0x72325F 0x8C4678;
        SUCCESS 0x1E7E4A 0x4CD489;
        WARNING 0x9A5B00 0xF0B44C;
        DANGER 0xC9302C 0xF27474;
        /// Wide bars: brighter than WARNING, which is made for text.
        AMBER 0xD08A1E 0xF0B44C;

    }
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
const I_SHIELD: char = '\u{EA18}';
const I_UP: char = '\u{E74A}';
const I_DOWN: char = '\u{E74B}';
const I_SCRIPT: char = '\u{E756}';
const I_UPDATE: char = '\u{E896}';

#[derive(Clone, Copy, PartialEq)]
enum Tone { Info, Green, Yellow, Red, Gray }

impl Tone {
    /// (background, border, text)
    fn colors(self) -> (Color32, Color32, Color32) {
        use pal::c;
        match self {
            Tone::Info => (c(0xF4EBF2, 0x33202E), c(0xE3C9DB, 0x553A4D), c(0x6B2E5A, 0xE6BBD9)),
            Tone::Green => (c(0xE6F4EC, 0x182C22), c(0xBFE2CE, 0x274A38), c(0x17663B, 0x7CE5A8)),
            Tone::Yellow => (c(0xFDF3DF, 0x2F2516), c(0xEAD09C, 0x523F22), c(0x824B00, 0xF7CD7A)),
            Tone::Red => (c(0xFCEAEA, 0x331B1D), c(0xF0C2C2, 0x5A2C30), c(0xA92420, 0xFCA5A5)),
            Tone::Gray => (c(0xECECEF, 0x2A2A2F), c(0xD8D8DF, 0x3C3C44), c(0x484850, 0xC4C4CC)),
        }
    }
    fn solid(self) -> Color32 {
        match self {
            Tone::Info => ACCENT(),
            Tone::Green => SUCCESS(),
            Tone::Yellow => WARNING(),
            Tone::Red => DANGER(),
            Tone::Gray => TEXT2(),
        }
    }
}

fn semibold() -> FontFamily {
    FontFamily::Name("semibold".into())
}
fn icons() -> FontFamily {
    FontFamily::Name("icons".into())
}

/// A read-only view of a file for the rest of the process's life (system fonts are not changed in place).
fn map_file(p: &std::path::Path) -> Option<&'static [u8]> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Memory::{CreateFileMappingW, FILE_MAP_READ, MapViewOfFile, PAGE_READONLY};
    let f = std::fs::File::open(p).ok()?;
    let n = f.metadata().ok()?.len() as usize;
    unsafe {
        let m = CreateFileMappingW(HANDLE(f.as_raw_handle() as _), None, PAGE_READONLY, 0, 0, None).ok()?;
        let v = MapViewOfFile(m, FILE_MAP_READ, 0, 0, 0);
        // The view keeps the mapping alive.
        let _ = CloseHandle(m);
        (!v.Value.is_null()).then(|| std::slice::from_raw_parts(v.Value as *const u8, n))
    }
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let dir = core::windows_dir().join("Fonts");
    let mut cache: std::collections::HashMap<&'static str, &'static [u8]> = Default::default();
    let mut reg = |fonts: &mut egui::FontDefinitions, key: &str, file: &'static str, index: u32| -> bool {
        let bytes = match cache.get(file) {
            Some(b) => *b,
            // Mapped, not read: the Chinese fonts are tens of megabytes of which a window needs a few pages.
            None => match map_file(&dir.join(file)) {
                Some(b) => {
                    cache.insert(file, b);
                    b
                }
                None => return false,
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

fn shadow(y: i8, blur: u8, light: u8, dark: u8) -> egui::epaint::Shadow {
    let a = if pal::is_dark() { dark } else { light };
    egui::epaint::Shadow { offset: [0, y], blur, spread: 0, color: Color32::from_black_alpha(a) }
}

/// Both themes are set up once; `App::ui` switches the palette to the one in use.
fn apply_style(ctx: &egui::Context, force: Option<bool>) {
    ctx.set_theme(match force {
        None => egui::ThemePreference::System,
        Some(true) => egui::ThemePreference::Dark,
        Some(false) => egui::ThemePreference::Light,
    });
    for dark in [false, true] {
        pal::set_dark(dark);
        style_for(ctx, dark);
    }
}

fn style_for(ctx: &egui::Context, dark: bool) {
    use egui::TextStyle as TS;
    ctx.style_mut_of(if dark { egui::Theme::Dark } else { egui::Theme::Light }, |s| {
        s.text_styles = [
            (TS::Heading, FontId::new(22.0, semibold())),
            (TS::Body, FontId::new(13.0, FontFamily::Proportional)),
            (TS::Button, FontId::new(13.0, FontFamily::Proportional)),
            (TS::Small, FontId::new(11.0, FontFamily::Proportional)),
            (TS::Monospace, FontId::new(12.0, FontFamily::Monospace)),
        ]
        .into();
        s.spacing.item_spacing = vec2(8.0, 6.0);
        s.spacing.button_padding = vec2(10.0, 4.0);
        s.spacing.interact_size.y = 28.0;
        s.spacing.window_margin = Margin::same(24);
        s.spacing.menu_margin = Margin::same(6);
        s.spacing.scroll.fade.strength = 0.0;
        // A click on a row's text is a click on the row; text to copy says so itself.
        s.interaction.selectable_labels = false;
        let v = &mut s.visuals;
        v.dark_mode = dark;
        v.panel_fill = BG();
        v.window_fill = POPUP();
        v.window_stroke = Stroke::new(1.0, BORDER());
        v.window_corner_radius = 12.into();
        v.menu_corner_radius = 10.into();
        v.extreme_bg_color = FIELD();
        v.faint_bg_color = HOVER();
        v.code_bg_color = RAISED();
        v.hyperlink_color = ACCENT();
        v.warn_fg_color = WARNING();
        v.error_fg_color = DANGER();
        v.weak_text_color = Some(TEXT3());
        v.selection.bg_fill = if dark { ACCENT_FILL().gamma_multiply(0.6) } else { pal::c(0xD4C6EE, 0xD4C6EE) };
        v.selection.stroke = Stroke::new(1.0, ACCENT());
        v.striped = false;
        v.window_shadow = shadow(12, 32, 38, 130);
        v.popup_shadow = shadow(6, 16, 30, 100);
        let w = &mut v.widgets;
        let set = |x: &mut egui::style::WidgetVisuals, bg: Color32, stroke: Stroke, fg: Color32| {
            x.bg_fill = bg;
            x.weak_bg_fill = bg;
            x.bg_stroke = stroke;
            x.fg_stroke = Stroke::new(1.0, fg);
            x.corner_radius = 6.into();
            x.expansion = 0.0;
        };
        set(&mut w.noninteractive, POPUP(), Stroke::new(1.0, BORDER()), TEXT());
        set(&mut w.inactive, RAISED(), Stroke::NONE, TEXT());
        set(&mut w.hovered, BTN_HOVER(), Stroke::NONE, TEXT());
        set(&mut w.active, BTN_ACTIVE(), Stroke::new(1.0, ACCENT()), TEXT());
        set(&mut w.open, BTN_HOVER(), Stroke::NONE, TEXT());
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

/// The one chip of the app: a result that leads to its timeline.
fn clickable_chip(ui: &mut egui::Ui, text: &str, tone: Tone) -> egui::Response {
    let (bg, _, fg) = tone.colors();
    let g = ui.painter().layout_no_wrap(text.to_owned(), FontId::new(11.0, semibold()), fg);
    let paint = |ui: &mut egui::Ui| {
        let (rect, resp) = ui.allocate_exact_size(vec2(g.size().x + 16.0, 20.0), Sense::click());
        ui.painter().rect_filled(rect, 10, bg);
        ui.painter().galley(rect.center() - g.size() / 2.0, g, fg);
        if resp.hovered() || resp.has_focus() {
            ui.painter().rect_stroke(rect, 10, Stroke::new(1.0, tone.solid()), StrokeKind::Inside);
        }
        resp
    };
    feel(ui, Feel::Button, paint).0.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// State as a small mark and plain text. The mark's shape differs too, so colour is never the only sign:
/// filled = fine, ring = nothing to do, diamond = wrong.
fn paint_mark(p: &egui::Painter, c: egui::Pos2, tone: Tone, r: f32) {
    match tone {
        Tone::Red => {
            let d = r * 1.25;
            p.add(egui::Shape::convex_polygon(vec![c + vec2(0.0, -d), c + vec2(d, 0.0), c + vec2(0.0, d), c + vec2(-d, 0.0)], DANGER(), Stroke::NONE));
        }
        Tone::Gray => {
            p.circle_stroke(c, r - 0.5, Stroke::new(1.5, TEXT3()));
        }
        _ => {
            p.circle_filled(c, r, tone.solid());
        }
    }
}

fn paint_status(p: &egui::Painter, left_center: egui::Pos2, text: &str, tone: Tone) {
    paint_mark(p, left_center + vec2(4.0, 0.0), tone, 3.5);
    let col = if matches!(tone, Tone::Red | Tone::Yellow) { tone.solid() } else { TEXT2() };
    p.text(left_center + vec2(14.0, 0.0), Align2::LEFT_CENTER, text, FontId::new(12.0, FontFamily::Proportional), col);
}

fn status(ui: &mut egui::Ui, text: &str, tone: Tone) -> egui::Response {
    let w = ui.painter().layout_no_wrap(text.to_owned(), FontId::new(12.0, FontFamily::Proportional), TEXT()).size().x + 14.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 20.0), Sense::hover());
    paint_status(ui.painter(), rect.left_center(), text, tone);
    resp
}

/// Windows' "Animation effects" setting.
fn motion() -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETCLIENTAREAANIMATION};
    let mut on = windows::core::BOOL(1);
    unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some(&mut on as *mut _ as *mut _), Default::default()).is_err() || on.as_bool() }
}

/// Two edges of something that moves to a new place.
#[derive(Clone, Copy)]
struct Glide {
    from: [f32; 2],
    to: [f32; 2],
    start: f64,
    secs: f32,
    seen: u64,
}

/// A CSS-style cubic-bezier(x1, y1, x2, y2).
fn bezier(p: [f32; 4], x: f32) -> f32 {
    let at = |a: f32, b: f32, t: f32| 3.0 * (1.0 - t) * (1.0 - t) * t * a + 3.0 * (1.0 - t) * t * t * b + t * t * t;
    let (mut lo, mut hi) = (0.0, 1.0);
    for _ in 0..16 {
        let t = (lo + hi) / 2.0;
        if at(p[0], p[2], t) < x { lo = t } else { hi = t }
    }
    at(p[1], p[3], (lo + hi) / 2.0)
}

#[derive(Clone, Copy, Default)]
struct Sink {
    x: f32,
    v: f32,
    until: f64,
    last: f64,
    down: bool,
    moving: bool,
}

/// How far something is pushed down, 0 to 1. It springs back when let go, going a little past its place
/// before it rests, like something afloat. A quick click is held long enough to be seen.
fn sink(ctx: &egui::Context, resp: &egui::Response) -> f32 {
    let (id, now) = (resp.id.with("sink"), ctx.input(|i| i.time));
    let mut s = ctx.data(|d| d.get_temp::<Sink>(id)).unwrap_or_default();
    let down = resp.is_pointer_button_down_on();
    if (!down && s.x == 0.0 && s.v == 0.0 && now >= s.until) || !motion() {
        return 0.0;
    }
    if down && !s.down {
        s.until = now + 0.09;
    }
    s.down = down;
    let held = down || now < s.until;
    // Stiffness and damping: quick and firm going down, loose coming up.
    let (to, k, c) = if held { (1.0, 1600.0, 75.0) } else { (0.0, 700.0, 26.0) };
    if !s.moving {
        // At rest no time passes.
        s.last = now;
    }
    let mut dt = ((now - s.last) as f32).clamp(0.0, 0.05);
    while dt > 0.0 {
        let h = dt.min(0.002);
        s.v += ((to - s.x) * k - s.v * c) * h;
        s.x += s.v * h;
        dt -= h;
    }
    s.last = now;
    let still = (s.x - to).abs() < 0.004 && s.v.abs() < 0.05;
    if still {
        (s.x, s.v) = (to, 0.0);
    }
    s.moving = !still;
    if !still || (held && !down) {
        ctx.request_repaint();
    }
    ctx.data_mut(|d| d.insert_temp(id, s));
    s.x
}

/// How something answers being pushed, as in WinUI: only what is an item of its own moves as a whole.
#[derive(Clone, Copy, PartialEq)]
enum Feel {
    /// Sidebar items and cards: sinks, as Windows' tiles do.
    Tile,
    /// Buttons with a label stay where they are and fade a little.
    Button,
    /// Coloured buttons have no other fill for the pointer, so they fade a little under it too.
    Accent,
    /// The symbol gives way, its button stays.
    Icon,
    /// What opens a menu or a list: its arrow dips.
    Chevron,
}

/// Draws something that can be pushed: `f` paints it and gives its response. Also says how far it is down.
fn feel(ui: &mut egui::Ui, kind: Feel, f: impl FnOnce(&mut egui::Ui) -> egui::Response) -> (egui::Response, f32) {
    use egui::emath::TSTransform;
    let (ctx, layer) = (ui.ctx().clone(), ui.layer_id());
    let next = || ctx.graphics_mut(|g| g.entry(layer).next_idx());
    let from = next();
    // The outline and the brighter fill are for the keyboard's focus; under the mouse a button gets quieter instead.
    let focus = ui.visuals().widgets.active;
    let mouse = ui.input(|i| i.pointer.any_down());
    if mouse {
        let w = &mut ui.visuals_mut().widgets;
        (w.active.bg_stroke, w.active.weak_bg_fill) = (Stroke::NONE, w.inactive.weak_bg_fill);
    }
    let r = f(ui);
    if mouse {
        ui.visuals_mut().widgets.active = focus;
    }
    let to = next();
    let down = if matches!(kind, Feel::Button | Feel::Accent) { 0.0 } else { sink(&ctx, &r) };
    let around = |c: egui::Pos2, s: f32, y: f32| TSTransform::new(c.to_vec2() * (1.0 - s) + vec2(0.0, y), s);
    if kind == Feel::Tile {
        if down != 0.0 {
            ctx.graphics_mut(|g| g.entry(layer).transform_range(from, to, around(r.rect.center(), 1.0 - 0.045 * down, down)));
        }
        return (r, down);
    }
    let fade = |name: &str, on: bool| ctx.animate_bool_with_time(r.id.with(name), on, 0.083);
    let dim = 0.24 * fade("dim", r.is_pointer_button_down_on()) + if kind == Feel::Accent { 0.1 * fade("over", r.hovered()) } else { 0.0 };
    if dim > 0.0 || down != 0.0 {
        ctx.graphics_mut(|g| {
            let list = g.entry(layer);
            for i in from.0..to.0 {
                list.mutate_shape(egui::layers::ShapeIdx(i), |s| {
                    if down != 0.0 && let egui::Shape::Text(x) = &s.shape {
                        match kind {
                            Feel::Icon => s.shape.transform(around(r.rect.center(), 1.0 - 0.16 * down, 0.0)),
                            Feel::Chevron if x.galley.text().starts_with(I_CHEV_D) => s.shape.transform(TSTransform::from_translation(vec2(0.0, 2.5 * down))),
                            _ => {}
                        }
                    }
                    if dim > 0.0 {
                        egui::epaint::shape_transform::adjust_colors(&mut s.shape, move |c| {
                            // Stands for "the text's own colour", which is faded by itself.
                            if *c != Color32::PLACEHOLDER {
                                *c = c.gamma_multiply(1.0 - dim);
                            }
                        });
                    }
                });
            }
        });
    }
    (r, down)
}

fn press(ui: &mut egui::Ui, b: egui::Button) -> egui::Response {
    feel(ui, Feel::Button, |ui| ui.add(b)).0
}

/// How much longer than at rest a stretching bar gets at most. WinUI's own reaches all the way from the old place
/// to the new one, which is too long in a tall list.
const STRETCH: f32 = 24.0;

impl Glide {
    /// Where the edges are after `k` (0 to 1) of the way. With `stretch` it moves like the bar in Windows' own
    /// navigation (the curves are WinUI's): a third of the time for the edge in front, which starts slowly, then
    /// the one behind catches up. On a long way both stay near their middle.
    fn at(&self, k: f32, stretch: bool) -> [f32; 2] {
        if k >= 1.0 {
            return self.to;
        }
        let (front, back) = if stretch {
            let (front, back) = (bezier([0.9, 0.1, 1.0, 0.2], (k * 3.0).min(1.0)), bezier([0.1, 0.9, 0.2, 1.0], ((k * 3.0 - 1.0) / 2.0).max(0.0)));
            let way = (self.to[0] - self.from[0]).abs().max((self.to[1] - self.from[1]).abs());
            let (middle, half) = ((front + back) / 2.0, (front - back) / 2.0 * STRETCH / way.max(STRETCH));
            (middle + half, middle - half)
        } else {
            let ease = 1.0 - (1.0 - k).powi(3);
            (ease, ease)
        };
        let down = self.to[0] > self.from[0];
        let edges = if down { [back, front] } else { [front, back] };
        let [a, b] = [0, 1].map(|i| egui::lerp(self.from[i]..=self.to[i], edges[i]));
        // Sent elsewhere again and again while it is still long, it must not add up.
        let most = self.to[1] - self.to[0] + STRETCH;
        match stretch && b - a > most {
            true if down => [b - most, b],
            true => [a, a + most],
            false => [a, b],
        }
    }
}

/// Where the two edges are now.
fn glide(ctx: &egui::Context, id: Id, to: [f32; 2], secs: f32, stretch: bool) -> [f32; 2] {
    let (now, pass) = (ctx.input(|i| i.time), ctx.cumulative_pass_nr());
    let at = |g: &Glide| {
        let k = if g.secs > 0.0 { (((now - g.start) as f32) / g.secs).clamp(0.0, 1.0) } else { 1.0 };
        (g.at(k, stretch), k < 1.0)
    };
    let mut g = match ctx.data(|d| d.get_temp::<Glide>(id)) {
        // Not on screen a moment ago: it is simply there.
        Some(g) if pass.saturating_sub(g.seen) <= 4 => g,
        _ => Glide { from: to, to, start: now, secs: 0.0, seen: pass },
    };
    if g.to != to {
        g = Glide { from: at(&g).0, to, start: now, secs: if motion() { secs } else { 0.0 }, seen: pass };
    }
    g.seen = pass;
    let (v, moving) = at(&g);
    ctx.data_mut(|d| d.insert_temp(id, g));
    if moving {
        ctx.request_repaint();
    }
    v
}

/// One choice out of a few, as one control.
fn segmented(ui: &mut egui::Ui, items: &[(String, Option<Color32>)], sel: usize) -> Option<usize> {
    let mut hit = None;
    let gs: Vec<_> = items
        .iter()
        .enumerate()
        .map(|(i, (s, dot))| {
            let fam = if i == sel { semibold() } else { FontFamily::Proportional };
            let g = ui.painter().layout_no_wrap(s.clone(), FontId::new(12.0, fam), if i == sel { TEXT() } else { TEXT2() });
            let w = g.size().x + 26.0 + if dot.is_some() { 10.0 } else { 0.0 };
            (g, w, *dot)
        })
        .collect();
    let total: f32 = gs.iter().map(|g| g.1).sum::<f32>() + 4.0;
    let (rect, _) = ui.allocate_exact_size(vec2(total, 28.0), Sense::hover());
    ui.painter().rect_filled(rect, 8, RAISED());
    if pal::is_dark() {
        ui.painter().rect_stroke(rect, 8, Stroke::new(1.0, BORDER_STRONG()), StrokeKind::Inside);
    }
    let mut x = rect.left() + 2.0;
    let base = ui.id().with(rect.min.x as i32).with(items.len());
    // The thumb slides to the new choice, under the labels.
    if let Some(s) = gs.get(sel) {
        let l = 2.0 + gs[..sel].iter().map(|g| g.1).sum::<f32>();
        let [a, b] = glide(ui.ctx(), base.with("thumb"), [l, l + s.1], 0.2, false);
        let r = Rect::from_min_max(egui::pos2(rect.left() + a, rect.top() + 2.0), egui::pos2(rect.left() + b, rect.top() + 26.0));
        if !pal::is_dark() {
            ui.painter().add(shadow(1, 3, 30, 0).as_shape(r, 6));
        }
        ui.painter().rect_filled(r, 6, pal::c(0xFFFFFF, 0x47474F));
    }
    for (i, (g, w, dot)) in gs.into_iter().enumerate() {
        let r = Rect::from_min_size(egui::pos2(x, rect.top() + 2.0), vec2(w, 24.0));
        x += w;
        let resp = ui.interact(r, base.with(i), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
        let p = ui.painter();
        if i != sel && resp.hovered() {
            p.rect_filled(r, 6, BTN_HOVER());
        }
        if resp.has_focus() {
            p.rect_stroke(r, 6, Stroke::new(2.0, ACCENT()), StrokeKind::Inside);
        }
        let mut at = r.center() - g.size() / 2.0;
        if let Some(c) = dot {
            p.circle_filled(egui::pos2(r.left() + 13.0, r.center().y), 3.0, c);
            at.x += 5.0;
        }
        p.galley(at, g, TEXT());
        if resp.clicked() && i != sel {
            hit = Some(i);
        }
    }
    hit
}

/// Text that acts: links and quiet row actions.
fn link(ui: &mut egui::Ui, text: &str, color: Color32) -> egui::Response {
    let g = ui.painter().layout_no_wrap(text.to_owned(), FontId::new(12.0, FontFamily::Proportional), color);
    let (rect, resp) = ui.allocate_exact_size(vec2(g.size().x, 24.0), Sense::click());
    let at = egui::pos2(rect.left(), rect.center().y - g.size().y / 2.0);
    if resp.hovered() || resp.has_focus() {
        ui.painter().hline(rect.x_range(), at.y + g.size().y, Stroke::new(1.0, color));
    }
    ui.painter().galley(at, g, color);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// "Managed by LogonLoom" badge shown instead of an on/off switch.
fn managed_badge(ui: &mut egui::Ui) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(36.0, 20.0), Sense::click());
    let p = ui.painter();
    p.rect_filled(rect, 10, if resp.hovered() { Tone::Info.colors().1 } else { Tone::Info.colors().0 });
    p.text(rect.center(), Align2::CENTER_CENTER, I_FLOW, FontId::new(11.0, icons()), ACCENT());
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn paint_box(p: &egui::Painter, b: Rect, on: bool, hovered: bool) {
    if on {
        p.rect_filled(b, 4, ACCENT_FILL());
        p.text(b.center(), Align2::CENTER_CENTER, I_CHECK, FontId::new(9.0, icons()), Color32::WHITE);
    } else {
        p.rect_filled(b, 4, FIELD());
        p.rect_stroke(b, 4, Stroke::new(1.0, if hovered { TEXT2() } else { OUTLINE() }), StrokeKind::Inside);
    }
}

/// Independent on/off filter: a check box and its label, all of it clickable.
fn check(ui: &mut egui::Ui, text: &str, on: bool) -> egui::Response {
    check_enabled(ui, text, on, true)
}

fn check_enabled(ui: &mut egui::Ui, text: &str, on: bool, enabled: bool) -> egui::Response {
    let col = if enabled { TEXT2() } else { TEXT3().gamma_multiply(0.65) };
    let g = ui.painter().layout_no_wrap(text.to_owned(), FontId::new(12.0, FontFamily::Proportional), col);
    let (rect, resp) = ui.allocate_exact_size(vec2(g.size().x + 22.0, 28.0), if enabled { Sense::click() } else { Sense::hover() });
    let p = ui.painter();
    let b = Rect::from_center_size(egui::pos2(rect.left() + 8.0, rect.center().y), vec2(14.0, 14.0));
    if enabled {
        paint_box(p, b, on, resp.hovered());
        if resp.has_focus() {
            p.rect_stroke(b.expand(2.0), 5, Stroke::new(1.5, ACCENT()), StrokeKind::Inside);
        }
    } else if on {
        p.rect_filled(b, 4, ACCENT_FILL().gamma_multiply(0.45));
        p.text(b.center(), Align2::CENTER_CENTER, I_CHECK, FontId::new(9.0, icons()), Color32::WHITE.gamma_multiply(0.7));
    } else {
        p.rect_filled(b, 4, FIELD().gamma_multiply(0.65));
        p.rect_stroke(b, 4, Stroke::new(1.0, OUTLINE().gamma_multiply(0.5)), StrokeKind::Inside);
    }
    p.galley(egui::pos2(rect.left() + 22.0, rect.center().y - g.size().y / 2.0), g, col);
    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Check box whose label truncates cleanly to the remaining row width (never squeezes sibling columns like PID).
fn check_trunc(ui: &mut egui::Ui, text: &str, on: bool, mono: bool) -> egui::Response {
    let avail = ui.available_width().max(48.0);
    let fam = if mono { FontFamily::Monospace } else { FontFamily::Proportional };
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), FontId::new(12.0, fam), TEXT2());
    job.wrap = egui::text::TextWrapping::truncate_at_width((avail - 24.0).max(20.0));
    let g = ui.painter().layout_job(job);
    let (rect, resp) = ui.allocate_exact_size(vec2((g.size().x + 22.0).min(avail), 24.0), Sense::click());
    let p = ui.painter();
    let b = Rect::from_center_size(egui::pos2(rect.left() + 8.0, rect.center().y), vec2(14.0, 14.0));
    paint_box(p, b, on, resp.hovered());
    if resp.has_focus() {
        p.rect_stroke(b.expand(2.0), 5, Stroke::new(1.5, ACCENT()), StrokeKind::Inside);
    }
    p.galley(egui::pos2(rect.left() + 22.0, rect.center().y - g.size().y / 2.0), g, TEXT2());
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Non-floating thin scrollbar style for dialogs so content stays flush with footer buttons when not overflowing,
/// and shows a clear, subtle scrollbar thumb when overflowing.
fn dialog_scroll_style() -> egui::style::ScrollStyle {
    egui::style::ScrollStyle {
        floating: false,
        bar_width: 6.0,
        bar_inner_margin: 8.0,
        bar_outer_margin: 0.0,
        floating_allocated_width: 0.0,
        foreground_color: false,
        ..egui::style::ScrollStyle::solid()
    }
}

/// Dialog `ScrollArea` with a crisp trackless Fluent pill scrollbar in both light and dark themes
/// (restores original widget visuals inside the scroll body so form inputs keep their exact chrome).
fn dialog_scroll_area<R>(
    ui: &mut egui::Ui,
    id: &str,
    max_height: f32,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> egui::scroll_area::ScrollAreaOutput<R> {
    let saved_visuals = ui.visuals().clone();
    ui.scope(|ui| {
        ui.spacing_mut().scroll = dialog_scroll_style();
        let v = ui.visuals_mut();
        v.extreme_bg_color = Color32::TRANSPARENT;
        v.widgets.inactive.bg_fill = pal::c(0xC2C2CC, 0x565662);
        v.widgets.hovered.bg_fill = pal::c(0x9E9EA9, 0x727280);
        v.widgets.active.bg_fill = pal::c(0x7E7E8A, 0x8E8E9C);
        v.widgets.inactive.corner_radius = 3.into();
        v.widgets.hovered.corner_radius = 3.into();
        v.widgets.active.corner_radius = 3.into();
        egui::ScrollArea::vertical()
            .id_salt(id)
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
            .auto_shrink([false, true])
            .max_height(max_height)
            .show(ui, |ui| {
                *ui.visuals_mut() = saved_visuals;
                ui.set_width(ui.available_width());
                add_contents(ui)
            })
    })
    .inner
}

/// Top and bottom 1 px boundary hairlines framing an overflowing dialog scroll viewport.
fn dialog_scroll_hairlines<R>(
    ui: &egui::Ui,
    content_x: egui::Rangef,
    out: &egui::scroll_area::ScrollAreaOutput<R>,
) {
    if out.content_size.y <= out.inner_rect.height() + 1.0 {
        return;
    }
    let col = pal::c(0xE0E0E5, 0x3A3A42);
    ui.painter().hline(content_x, out.inner_rect.top() - 1.0, Stroke::new(1.0, col));
    ui.painter().hline(content_x, out.inner_rect.bottom() + 1.0, Stroke::new(1.0, col));
}

/// Subtle 1 px border for ComboBoxes in dark mode so their silhouette matches adjacent inputs.
fn combo_chrome<R>(ui: &mut egui::Ui, f: impl FnOnce(&mut egui::Ui) -> R) -> R {
    if !pal::is_dark() {
        return f(ui);
    }
    ui.scope(|ui| {
        ui.visuals_mut().widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_STRONG());
        ui.visuals_mut().widgets.hovered.bg_stroke = Stroke::new(1.0, TEXT3());
        f(ui)
    })
    .inner
}

/// What the shield next to a switch means for this entry.
fn admin_tip(e: &StartupEntry) -> &'static str {
    match e.kind {
        SourceKind::Service => t("更改此服务的启动类型需要管理员权限。", "Changing this service's startup type needs administrator rights."),
        SourceKind::Task => t("更改此任务需要管理员权限。", "Changing this task needs administrator rights."),
        _ => t("此项目适用于所有用户，更改需要管理员权限。", "This item applies to all users. Changing it needs administrator rights."),
    }
}

/// Instead of a switch that cannot be used: shows on/off and a lock. Clicking it explains why.
fn locked_switch(ui: &mut egui::Ui, on: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(36.0, 20.0), Sense::click());
    let p = ui.painter();
    p.rect_filled(rect, 10, RAISED());
    p.rect_stroke(rect, 10, Stroke::new(1.0, if resp.hovered() { TEXT3() } else { BORDER() }), StrokeKind::Inside);
    paint_mark(p, egui::pos2(rect.left() + 10.0, rect.center().y), if on { Tone::Info } else { Tone::Gray }, 3.5);
    p.text(egui::pos2(rect.right() - 11.0, rect.center().y), Align2::CENTER_CENTER, I_LOCK, FontId::new(10.0, icons()), TEXT2());
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Something is going on. Ten frames a second are enough for that; a stock spinner redraws at the screen's rate.
fn busy_mark(ui: &mut egui::Ui) {
    let (r, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
    let n = (ui.input(|i| i.time) * 10.0) as i32 % 8;
    for k in 0..8 {
        let a = k as f32 * std::f32::consts::TAU / 8.0;
        let age = (n - k).rem_euclid(8) as f32 / 8.0;
        ui.painter().circle_filled(r.center() + vec2(a.sin(), -a.cos()) * 5.0, 1.2, TEXT2().gamma_multiply(1.0 - age * 0.85));
    }
    ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
}

/// On/off switch.
fn switch(ui: &mut egui::Ui, on: bool, enabled: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(36.0, 20.0), if enabled { Sense::click() } else { Sense::hover() });
    paint_switch(ui, rect, resp, on, enabled)
}

fn paint_switch(ui: &egui::Ui, rect: Rect, resp: egui::Response, on: bool, enabled: bool) -> egui::Response {
    let k = ui.ctx().animate_bool_responsive(resp.id, on);
    let a = if enabled { 1.0 } else { 0.4 };
    let p = ui.painter();
    let track = if on { ACCENT_FILL() } else { RAISED() };
    p.rect_filled(rect, 10, track.gamma_multiply(a));
    if !on {
        p.rect_stroke(rect, 10, Stroke::new(1.0, OUTLINE().gamma_multiply(a)), StrokeKind::Inside);
    }
    // WinUI's knob: 12 at rest, 14 under the pointer, stretched to 17 × 14 while pushed.
    let (w, h) = if enabled && resp.is_pointer_button_down_on() { (17.0, 14.0) } else if enabled && resp.hovered() { (14.0, 14.0) } else { (12.0, 12.0) };
    let secs = if motion() { 0.083 } else { 0.0 };
    let w = ui.ctx().animate_value_with_time(resp.id.with("w"), w, secs);
    let h = ui.ctx().animate_value_with_time(resp.id.with("h"), h, secs);
    let x = egui::lerp(rect.left() + 10.0 + (w - h) / 2.0..=rect.right() - 10.0 - (w - h) / 2.0, k);
    let knob = if on { Color32::WHITE } else { pal::c(0x7A7A84, 0xB4B4BC) };
    p.rect_filled(Rect::from_center_size(egui::pos2(x, rect.center().y), vec2(w, h)), h / 2.0, knob.gamma_multiply(a));
    if resp.has_focus() {
        p.rect_stroke(rect.expand(2.0), 12, Stroke::new(1.5, ACCENT()), StrokeKind::Inside);
    }
    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

fn icon_button(ui: &mut egui::Ui, code: char, tip: &str) -> egui::Response {
    let b = egui::Button::new(ico(code, 13.0, TEXT2())).frame_when_inactive(false).min_size(vec2(28.0, 28.0));
    let r = feel(ui, Feel::Icon, |ui| ui.add(b)).0;
    if tip.is_empty() { r } else { r.on_hover_text(tip) }
}

const FIELD_IN: Margin = Margin { left: 8, right: 8, top: 4, bottom: 4 };

/// A number that can be typed or dragged, outlined like the other fields.
fn number(ui: &mut egui::Ui, d: egui::DragValue) -> egui::Response {
    ui.scope(|ui| {
        let w = &mut ui.visuals_mut().widgets.inactive;
        (w.bg_stroke, w.weak_bg_fill) = (Stroke::new(1.0, BORDER_STRONG()), FIELD());
        ui.spacing_mut().interact_size = vec2(64.0, 26.0);
        ui.add(d)
    })
    .inner
}

/// The small arrow that says "a menu opens here".
fn opens(j: egui::text::LayoutJob) -> egui::Button<'static> {
    // A text of its own, so that it can move by itself.
    egui::Button::new((j, ico(I_CHEV_D, 9.0, TEXT3()))).gap(7.0).min_size(vec2(0.0, 28.0))
}

/// A text field with an outline, so it is seen as one on any surface.
fn field(ui: &mut egui::Ui, e: egui::TextEdit) -> egui::Response {
    ui.scope(|ui| {
        ui.visuals_mut().widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_STRONG());
        ui.visuals_mut().widgets.hovered.bg_stroke = Stroke::new(1.0, TEXT3());
        ui.add(e)
    })
    .inner
}

/// ⋯ with a menu behind it.
fn more_menu(ui: &mut egui::Ui, col: Color32, f: impl FnOnce(&mut egui::Ui)) {
    let b = egui::Button::new(ico(I_MORE, 13.0, col)).frame_when_inactive(false).min_size(vec2(28.0, 28.0));
    menu_button(ui, Feel::Icon, b, f);
}

/// The menu itself is drawn elsewhere and stays as it is.
fn menu_button(ui: &mut egui::Ui, kind: Feel, b: egui::Button, f: impl FnOnce(&mut egui::Ui)) {
    feel(ui, kind, |ui| egui::containers::menu::MenuButton::from_button(b).ui(ui, f).0);
}

fn primary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    feel(ui, Feel::Accent, |ui| ui.add(egui::Button::new(sbt(text, 13.0, Color32::WHITE)).fill(ACCENT_FILL()).stroke(Stroke::NONE).min_size(vec2(0.0, 28.0)))).0
}

fn button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    press(ui, egui::Button::new(text).min_size(vec2(0.0, 28.0)))
}

fn primary_ico_button(ui: &mut egui::Ui, code: char, text: &str) -> egui::Response {
    feel(ui, Feel::Accent, |ui| ui.add(egui::Button::new(ico_txt(code, text, 13.0, semibold(), Color32::WHITE)).fill(ACCENT_FILL()).stroke(Stroke::NONE).min_size(vec2(0.0, 28.0)))).0
}

/// A button after which Windows asks for permission.
fn shield_button(ui: &mut egui::Ui, text: &str, primary: bool) -> egui::Response {
    if primary {
        return primary_ico_button(ui, I_SHIELD, text);
    }
    press(ui, egui::Button::new(ico_txt(I_SHIELD, text, 13.0, FontFamily::Proportional, TEXT())).min_size(vec2(0.0, 28.0)))
}

fn danger_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let (bg, border, fg) = Tone::Red.colors();
    feel(ui, Feel::Accent, |ui| ui.add(egui::Button::new(sbt(text, 13.0, fg)).fill(bg).stroke(Stroke::new(1.0, border)).min_size(vec2(0.0, 28.0)))).0
}

fn card() -> Frame {
    Frame::new().fill(SURFACE()).stroke(Stroke::new(1.0, BORDER())).corner_radius(10)
}

fn page_header(ui: &mut egui::Ui, title: &str, right: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        ui.set_min_height(30.0);
        ui.label(sbt(title, 22.0, TEXT()));
        ui.with_layout(Layout::right_to_left(Align::Center), right);
    });
    ui.add_space(14.0);
}

fn section_title(ui: &mut egui::Ui, title: &str, sub: &str) {
    // One text layout, so both sizes share a baseline.
    let mut j = egui::text::LayoutJob::default();
    let f = |fam: FontFamily, s: f32, color: Color32| egui::TextFormat { font_id: FontId::new(s, fam), color, ..Default::default() };
    j.append(title, 4.0, f(semibold(), 12.0, TEXT2()));
    if !sub.is_empty() {
        j.append(sub, 10.0, f(FontFamily::Proportional, 12.0, TEXT3()));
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
    ui.spacing_mut().item_spacing.y = 0.0;
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::hover());
    let p = ui.painter();
    for (r, l) in split(rect, widths).iter().zip(labels) {
        p.text(r.left_center(), Align2::LEFT_CENTER, *l, FontId::new(12.0, FontFamily::Proportional), TEXT3());
    }
    p.hline(rect.x_range(), rect.bottom() - 0.5, Stroke::new(1.0, BORDER()));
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
        // Waiting for one's turn is part of the plan, not a warning.
        ItemState::WaitingDelay | ItemState::WaitingDependency | ItemState::WaitingCondition => Tone::Gray,
        ItemState::AlreadyRunning | ItemState::Disabled | ItemState::Cancelled => Tone::Gray,
        ItemState::Launching => Tone::Info,
        s if s.is_bad() => Tone::Red,
        _ => Tone::Yellow,
    }
}

fn entry_status(e: &StartupEntry) -> Option<(&'static str, Tone)> {
    if e.file == FileState::Missing {
        return Some((t("找不到文件", "File not found"), Tone::Red));
    }
    match e.health {
        Health::Error => Some((t("错误", "Error"), Tone::Red)),
        Health::Warning => Some((if e.ambiguous_path { t("路径缺少引号", "Unquoted path") } else { t("注意", "Attention") }, Tone::Yellow)),
        Health::Info => Some((if e.ambiguous_path { t("路径缺少引号", "Unquoted path") } else { t("信息", "Info") }, Tone::Gray)),
        // A managed entry is off on purpose: LogonLoom starts it.
        Health::Ok if e.state == NativeState::Disabled && (!e.managed || e.kind == SourceKind::Task) => Some((t("已禁用", "Disabled"), Tone::Gray)),
        Health::Ok => None,
    }
}

fn is_problem(e: &StartupEntry) -> bool {
    e.file == FileState::Missing || matches!(e.health, Health::Warning | Health::Error)
}

fn group_title(g: Group) -> (&'static str, &'static str) {
    match g {
        Group::High => (t("高", "High"), t("最先启动", "Starts first")),
        Group::Medium => (t("中", "Medium"), t("在“高”之后启动", "Starts after High")),
        Group::Low => (t("低", "Low"), t("在“中”之后启动", "Starts after Medium")),
        Group::Delayed => (t("延迟", "Delayed"), ""),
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
enum Tab { Inventory, Managed, Timeline, Scripts, History, Settings }

#[derive(PartialEq, Clone, Copy)]
enum InvFilter { All, Problems, Managed }

fn extra_procs_to_text(list: &[String]) -> String {
    list.join(", ")
}

fn parse_extra_procs(text: &str) -> Vec<String> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = vec![];
    for part in text.split([',', '，', ';', '；', '\n', '\r']) {
        let s = part.trim().trim_matches('"').trim();
        if s.is_empty() {
            continue;
        }
        let key = s.to_lowercase();
        if seen.insert(key) {
            out.push(s.to_string());
        }
    }
    out
}

struct Editor {
    item: ManagedItem,
    /// As it was when the editor opened: untouched switches keep whatever is on disk by now.
    orig: ManagedItem,
    is_new: bool,
    /// Ids of the items it waits for (or what the file says, when that no longer exists).
    deps: Vec<String>,
    wait_for: String,
    ready_when: String,
    extra_procs_text: String,
    /// Remembered non-zero custom affinity mask while switching between affinity modes / presets.
    custom_mask: u64,
    /// Scroll the form to bottom for the next few frames (used by `--play` screenshot scripts).
    scroll_bottom_frames: u8,
    errors: Vec<String>,
    /// Closing was asked for with unsaved edits.
    leaving: bool,
    /// Texts and dependencies as they were, to see whether anything was edited.
    start: (Vec<String>, String, String),
}

impl Editor {
    fn new(item: ManagedItem, deps: Vec<String>, is_new: bool, topo: &CpuTopology) -> Self {
        let (w, r) = (Condition::to_lines(&item.wait_for), Condition::to_lines(&item.ready_when));
        let extra_procs_text = extra_procs_to_text(&item.limits.extra_processes);
        let custom_mask = match item.limits.affinity {
            CpuAffinity::Mask(m) if (m & topo.system_mask) != 0 => m & topo.system_mask,
            _ if topo.single_core_mask != 0 => topo.single_core_mask,
            _ if topo.system_mask != 0 => limits::highest_bit(topo.system_mask),
            _ => 1,
        };
        Editor {
            start: (deps.clone(), w.clone(), r.clone()),
            orig: item.clone(),
            item,
            is_new,
            deps,
            wait_for: w,
            ready_when: r,
            extra_procs_text,
            custom_mask,
            scroll_bottom_frames: 0,
            errors: vec![],
            leaving: false,
        }
    }

    fn blank(g: Group, topo: &CpuTopology) -> Self {
        let mut it = ManagedItem::new("", Target { kind: TargetKind::Exe, path: String::new(), args: String::new(), work_dir: String::new(), ps_bypass: false, use_pwsh: false });
        it.group = g;
        Self::new(it, vec![], true, topo)
    }

    fn dirty(&self) -> bool {
        let (a, b) = (&self.item, &self.orig);
        (&self.deps, &self.wait_for, &self.ready_when) != (&self.start.0, &self.start.1, &self.start.2)
            || serde_json::to_string(a).ok() != serde_json::to_string(b).ok()
    }
}

enum DetectObsMsg {
    Progress { left_secs: u8, result: limits::RelatedScanResult },
    Done { result: limits::RelatedScanResult },
    Error(String),
}

struct DetectDialog {
    item: ManagedItem,
    /// Saved limits used if "Launch and observe 15 s" launches the app (never applies unsaved draft limits).
    launch_limits: ResourceLimits,
    result: limits::RelatedScanResult,
    scanning: bool,
    scan_rx: Option<Receiver<Result<limits::RelatedScanResult, String>>>,
    observing: bool,
    obs_left_secs: u8,
    obs_cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    obs_rx: Option<Receiver<DetectObsMsg>>,
    obs_error: Option<String>,
    include_install_dir: bool,
    /// Lowercase bare process names checked in Group 2 (same install-folder companions).
    checked_companions: HashSet<String>,
    /// Original display/path strings checked in Group 3 (newly appeared cross-folder processes).
    checked_other: HashMap<String, String>,
    has_observed: bool,
}

impl Drop for DetectDialog {
    fn drop(&mut self) {
        if let Some(c) = &self.obs_cancel {
            c.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

struct TakeDialog {
    entry: StartupEntry,
    group: Group,
    delay: u32,
    deps: Vec<String>,
    /// Also create the logon task when it is missing: without it nothing would start the program.
    with_task: bool,
}

/// What was asked for about one autostart entry.
#[derive(Clone, Copy, PartialEq)]
enum Act { Switch(bool), Mine, Details, Locked, Copy, Open, Goto, Take, ClearFilters, ShowServices }

/// What was asked for about one orchestrated item.
#[derive(Clone, Copy, PartialEq)]
enum MAct { Toggle, Edit, Run, Timeline, Up, Down, Group(Group), Release }

/// The latest scan on disk, so the window opens with a list instead of an empty page.
#[derive(serde::Serialize, serde::Deserialize)]
struct ScanCache {
    version: String,
    english: bool,
    scan: ScanResult,
    task_installed: bool,
    task_problem: Option<String>,
}

fn scan_cache() -> std::path::PathBuf {
    paths::root().join("scan-cache.json")
}

/// How an item fared the last time LogonLoom dealt with it, since (and including) the last logon.
struct Last {
    state: ItemState,
    secs: f64,
    run: String,
}

struct Confirm {
    title: String,
    body: String,
    button: String,
    item_id: String,
    /// Not an item to give back but a service to switch to manual.
    service: Option<Box<StartupEntry>>,
    /// Windows will ask for permission afterwards.
    admin: bool,
}

struct Toast {
    msg: String,
    tone: Tone,
    undo: Option<String>,
    /// The item of the plan it is about.
    edit: Option<String>,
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
    detect: Option<DetectDialog>,
    picker: Option<Picker>,
    /// What the picker offered last, shown at once the next time while it looks again.
    picks: Option<Vec<Pick>>,
    pick_rx: Option<Receiver<Loaded>>,
    /// With whether it is all white or all black.
    icons: HashMap<String, (egui::TextureHandle, Option<bool>)>,
    take: Option<TakeDialog>,
    confirm: Option<Confirm>,
    toasts: Vec<Toast>,
    runs: Vec<RunSummary>,
    /// The run on the timeline page; none = the last logon.
    run_sel: Option<String>,
    /// The run started from this window that is still going on, and when its file was last read.
    active: Option<(String, f64)>,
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
    /// The exe was updated under the running tray or this window: one restart finishes it.
    outdated: bool,
    upd: update::Status,
    upd_open: bool,
    /// The update being downloaded or installed.
    upd_run: Option<std::sync::Arc<update::Progress>>,
    upd_err: Option<String>,
    upd_checking: bool,
    /// Lower-case text to search in, one per scan entry.
    hay: Vec<String>,
    /// Column of the inventory to sort by, and whether ascending.
    sort: Option<(usize, bool)>,
    /// Switches being written: shown in their new position already.
    pending: HashMap<String, bool>,
    /// Changes made in this window that Ctrl+Z takes back, newest last.
    undo_stack: Vec<String>,
    /// One quiet rescan after a burst of changes.
    rescan_at: Option<f64>,
    scanned_at: Option<std::time::Instant>,
    focused: bool,
    /// Is the program of an orchestrated item running now? None = cannot be told.
    live: HashMap<String, Option<bool>>,
    /// Live matched-process compliance info per limited item (for Startup plan hover tooltips).
    live_limits: HashMap<String, limits::ItemLimitsCheckJson>,
    live_rx: Option<Receiver<(HashMap<String, Option<bool>>, HashMap<String, limits::ItemLimitsCheckJson>)>>,
    live_for: Option<Tab>,
    /// Optional demo CPU topology (ONLY loaded in `--play` screenshot mode when `demo-topology.json` exists).
    demo_topo: Option<CpuTopology>,
    toast_hover: bool,
    material: Option<bool>,
    play: Option<Play>,
    scripts: Vec<Script>,
    reports: HashMap<String, Report>,
    scripts_rx: Option<Receiver<HashMap<String, Report>>>,
    looked_at: f64,
    script_ed: Option<ScriptEd>,
    /// The script removed last, for "Undo".
    removed: Option<Script>,
}

/// The undo of a removed script, beside those of changes to Windows.
const UNDO_SCRIPT: &str = "script";
/// Followed by the id of the item that was added.
const UNDO_ADD: &str = "add:";

impl App {
    fn new(ctx: &egui::Context, opt: Options) -> Self {
        install_fonts(ctx);
        apply_style(ctx, opt.theme.as_deref().map(|t| t == "dark"));
        let cfg = AppConfig::load();
        core::set_english(cfg.english);
        let tab = match opt.tab.as_deref() {
            Some("managed") => Tab::Managed,
            Some("timeline") => Tab::Timeline,
            Some("scripts") => Tab::Scripts,
            Some("history") => Tab::History,
            Some("settings") => Tab::Settings,
            _ => Tab::Inventory,
        };
        let shot = opt.shot;
        let mut a = App {
            tab,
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
            detect: None,
            picker: None,
            picks: None,
            pick_rx: None,
            icons: Default::default(),
            take: None,
            confirm: None,
            toasts: vec![],
            runs: vec![],
            run_sel: None,
            active: None,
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
            outdated: false,
            upd: Default::default(),
            upd_open: opt.tab.as_deref() == Some("update"),
            upd_run: None,
            upd_err: None,
            upd_checking: false,
            hay: vec![],
            sort: None,
            pending: HashMap::new(),
            undo_stack: vec![],
            rescan_at: None,
            scanned_at: None,
            focused: true,
            live: HashMap::new(),
            live_limits: HashMap::new(),
            live_rx: None,
            live_for: None,
            demo_topo: (opt.play.is_some() && core::test_dir().is_none())
                .then(|| std::fs::read_to_string(paths::root().join("demo-topology.json")).ok())
                .flatten()
                .and_then(|s| serde_json::from_str::<CpuTopology>(&s).ok()),
            toast_hover: false,
            material: None,
            play: opt.play.map(|p| Play::load(&p.0)),
            scripts: vec![],
            reports: HashMap::new(),
            scripts_rx: None,
            looked_at: 0.0,
            script_ed: None,
            removed: None,
        };
        // The scan of last time first; the real one replaces it within a second.
        let cached = std::fs::read_to_string(scan_cache()).ok().and_then(|s| serde_json::from_str::<ScanCache>(&s).ok());
        if let Some(c) = cached.filter(|c| a.shot.is_none() && c.version == crate::VERSION && c.english == a.cfg.english) {
            a.set_scan(c.scan, c.task_installed, c.task_problem);
        }
        a.reload();
        if a.acts() && !a.upd.updated_from.is_empty() && core::build_id() == core::disk_build_id() {
            if a.upd.updated_from != crate::VERSION {
                a.toast(ctx, tf!("LogonLoom 已更新到 {}。", "LogonLoom was updated to {}.", crate::VERSION), Tone::Green, None);
            }
            let _ = update::Status::change(|s| s.updated_from.clear());
        }
        a.start_scan(ctx, false);
        a.check_scripts(ctx);
        a
    }

    /// Everything that is read from LogonLoom's own files.
    fn reload(&mut self) {
        self.managed = ManagedConfig::load();
        self.outdated = self.acts() && outdated();
        self.upd = update::Status::load();
        self.runs = orchestrate::recent_runs(30);
        self.history = changes::history();
    }

    fn refresh_all(&mut self, ctx: &egui::Context, verify: bool) {
        self.reload();
        self.live_for = None;
        self.start_scan(ctx, verify);
    }

    fn set_scan(&mut self, r: ScanResult, installed: bool, problem: Option<String>) {
        self.hay = r.entries.iter().map(|e| [e.name.as_str(), &e.raw_command, &e.publisher, &e.source_label, &e.location, &e.extra, e.exe.as_deref().unwrap_or("")].join("\n").to_lowercase()).collect();
        self.task_known = true;
        self.task_installed = installed;
        self.task_problem = problem;
        self.scan = Some(r);
    }

    /// A scan started later replaces this one's result, so an old picture never overwrites a new one.
    fn start_scan(&mut self, ctx: &egui::Context, verify: bool) {
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        // Signatures stay on once asked for (each file is only checked once).
        let verify = verify || self.verified;
        let (english, keep) = (self.cfg.english, self.shot.is_none());
        // A played script may bring made-up entries, for pictures that show nobody's PC.
        if let Some(r) = self.play.is_some().then(|| std::fs::read_to_string(paths::root().join("demo-scan.json")).ok()).flatten().and_then(|s| serde_json::from_str::<ScanResult>(&s).ok()) {
            let _ = tx.send((r, true, None));
            self.rescan_at = None;
            self.scanned_at = Some(std::time::Instant::now());
            self.scan_rx = Some(rx);
            return;
        }
        std::thread::spawn(move || {
            crate::tasks::com_init();
            // Task Scheduler (COM, MTA) is only used off the UI thread.
            let c = ScanCache { version: crate::VERSION.into(), english, scan: crate::scan_now(verify), task_installed: takeover::self_task_installed(), task_problem: takeover::self_task_problem() };
            let text = keep.then(|| serde_json::to_string(&c).ok()).flatten();
            let _ = tx.send((c.scan, c.task_installed, c.task_problem));
            ctx.request_repaint();
            if let Some(text) = text {
                let tmp = scan_cache().with_extension(format!("{}.tmp", std::process::id()));
                if std::fs::write(&tmp, text).is_err() || std::fs::rename(&tmp, scan_cache()).is_err() {
                    let _ = std::fs::remove_file(&tmp);
                }
            }
        });
        self.rescan_at = None;
        self.scanned_at = Some(std::time::Instant::now());
        self.scan_rx = Some(rx);
    }

    /// The window already shows the outcome of a change; check it against Windows once things are quiet.
    fn rescan_soon(&mut self, ctx: &egui::Context) {
        // A scan that began before the change would bring the old state back.
        self.scan_rx = None;
        self.rescan_at = Some(ctx.input(|i| i.time) + 1.2);
        ctx.request_repaint_after(std::time::Duration::from_millis(1250));
    }

    fn set_state(&mut self, entry_id: &str, on: bool) {
        if let Some(e) = self.scan.as_mut().and_then(|s| s.entries.iter_mut().find(|e| e.id == entry_id)) {
            e.state = if on { NativeState::Enabled } else { NativeState::Disabled };
        }
    }

    /// Switch an autostart entry: the switch moves at once, the change is journaled and can be undone.
    fn switch_entry(&mut self, ctx: &egui::Context, e: StartupEntry, on: bool) {
        if self.pending.contains_key(&e.id) {
            return;
        }
        if e.kind == SourceKind::Service && !on {
            self.confirm = Some(Confirm {
                title: tf!("将“{}”改为手动启动？", "Set “{}” to start manually?", e.name),
                body: t("此服务将不再随 Windows 自动启动，其他应用仍可在需要时启动它。依赖此服务的功能可能无法正常使用。正在运行的服务不受影响。", "This service no longer starts with Windows. Other apps can still start it when they need it. Features that rely on it might not work. A running service isn't affected.").into(),
                button: t("改为手动", "Set to manual").into(),
                item_id: String::new(),
                service: Some(Box::new(e)),
                admin: true,
            });
            return;
        }
        self.write_switch(ctx, e, on);
    }

    fn write_switch(&mut self, ctx: &egui::Context, e: StartupEntry, on: bool) {
        let service = e.kind == SourceKind::Service;
        let label = if e.needs_admin { t("正在等待管理员许可…", "Waiting for administrator approval…") } else { t("正在更改…", "Saving changes…") };
        let (id, name) = (e.id.clone(), e.name.clone());
        // Switching a task off stops all of its triggers, not only the one at logon.
        let more = !on && e.kind == SourceKind::Task && e.extra.split(['；', ';']).next().is_some_and(|x| x.contains(", "));
        let key = id.clone();
        let playing = self.play.is_some();
        let action = if on { Action::Enable } else { Action::Disable };
        let started = self.work(ctx, label.into(), true, move || if playing { play_write(&e, on, action) } else { changes::set_enabled(&e, on, action, None, "") }, move |a, ctx, r| {
            a.pending.remove(&id);
            match r {
                Ok(rec) => {
                    a.set_state(&id, on);
                    a.undo_stack.push(rec.op_id.clone());
                    a.history = changes::history();
                    let msg = match (on, more) {
                        (true, _) if service => tf!("已将“{}”恢复为自动启动。", "“{}” starts automatically again.", name),
                        (false, _) if service => tf!("已将“{}”改为手动启动。", "“{}” now starts manually.", name),
                        (true, _) => tf!("已启用“{}”。登录时将自动启动。", "“{}” enabled. It starts when you sign in.", name),
                        (false, true) => tf!("已禁用“{}”。此计划任务的所有触发器均已停用。", "“{}” disabled, including the task's other triggers.", name),
                        (false, false) => tf!("已禁用“{}”。登录时不再自动启动。", "“{}” disabled. It no longer starts when you sign in.", name),
                    };
                    a.toast(ctx, msg, Tone::Green, Some(rec.op_id));
                }
                // The user said no to Windows: they know, and nothing happened.
                Err(err) if err == crate::elevate::cancelled() => {}
                Err(err) => {
                    a.history = changes::history();
                    a.toast(ctx, tf!("无法更改“{}”。{}", "Couldn't change “{}”. {}", name, err), Tone::Red, None);
                }
            }
            a.rescan_soon(ctx);
        });
        if started {
            self.pending.insert(key, on);
        }
    }

    /// Take one change back; the toast says which.
    fn undo(&mut self, ctx: &egui::Context, op: String) {
        if op == UNDO_SCRIPT {
            self.undo_stack.retain(|x| x != &op);
            self.toasts.retain(|x| x.undo.as_ref() != Some(&op));
            if let Some(s) = self.removed.take() {
                self.put_script(ctx, s);
            }
            return;
        }
        if let Some(id) = op.strip_prefix(UNDO_ADD) {
            self.undo_stack.retain(|x| x != &op);
            self.toasts.retain(|x| x.undo.as_ref() != Some(&op));
            self.mutate(ctx, |c| {
                c.items.retain(|i| i.id != id || i.pending || i.origin.is_some());
                Ok(())
            });
            return;
        }
        let Some(rec) = self.history.iter().find(|r| r.op_id == op).cloned() else {
            self.undo_stack.retain(|x| x != &op);
            return;
        };
        let (id, on) = (rec.entry_id.clone(), rec.before.is_enabled());
        let (key, op2) = (id.clone(), op.clone());
        let playing = self.play.is_some().then(|| rec.clone());
        let started = self.work(ctx, t("正在撤销…", "Undoing…").into(), true, move || if let Some(r) = playing { play_undo(r) } else { changes::undo(&op2) }, move |a, ctx, r| {
            a.pending.remove(&id);
            match r {
                Ok(msg) => {
                    a.undo_stack.retain(|x| x != &op);
                    a.toasts.retain(|x| x.undo.as_ref() != Some(&op));
                    a.set_state(&id, on);
                    let msg = match rec.action {
                        _ if rec.after.service.is_some() => tf!("已撤销更改。“{}”的启动类型：{}。", "Change undone. Startup type of “{}”: {}.", rec.entry_name, rec.before.describe()),
                        Action::Disable => tf!("已撤销更改。“{}”已启用。", "Change undone. “{}” is enabled.", rec.entry_name),
                        Action::Enable => tf!("已撤销更改。“{}”已禁用。", "Change undone. “{}” is disabled.", rec.entry_name),
                        _ => msg,
                    };
                    a.toast(ctx, msg, Tone::Green, None);
                }
                // Nothing was undone, so the way to undo stays.
                Err(e) if e == crate::elevate::cancelled() => {}
                Err(e) => {
                    a.toasts.retain(|x| x.undo.as_ref() != Some(&op));
                    a.toast(ctx, e, Tone::Red, Some(op));
                }
            }
            a.managed = ManagedConfig::load();
            a.history = changes::history();
            a.rescan_soon(ctx);
        });
        if started {
            self.pending.insert(key, on);
        }
    }

    /// The latest outcome of every item since the last logon. Trying one item by hand updates that item
    /// only; it does not wipe out what happened at logon.
    fn latest(&self) -> HashMap<String, Last> {
        let mut out = HashMap::new();
        for r in &self.runs {
            for (id, s) in &r.last {
                if !out.contains_key(id) {
                    let secs = r.events.iter().rev().find(|e| &e.item_id == id).map(|e| e.offset).unwrap_or(0.0);
                    out.insert(id.clone(), Last { state: *s, secs, run: r.run_id.clone() });
                }
            }
            if r.base_kind == "logon" {
                break;
            }
        }
        out
    }

    fn last_logon(&self) -> Option<&RunSummary> {
        self.runs.iter().find(|r| r.base_kind == "logon")
    }

    /// Items whose latest outcome is bad and that are still managed.
    fn bad_now(&self) -> usize {
        self.latest().iter().filter(|(id, l)| l.state.is_bad() && self.managed.items.iter().any(|i| &i.id == *id)).count()
    }

    /// Active CPU topology (uses optional `demo_topo` ONLY in `--play` screenshot mode).
    fn topo(&self) -> &CpuTopology {
        self.demo_topo.as_ref().unwrap_or_else(|| limits::topology())
    }

    /// Look once, in the background, which orchestrated programs are running (and live limit compliance).
    fn check_live(&mut self, ctx: &egui::Context) {
        let managed = self.managed.clone();
        let items = managed.items.clone();
        let demo = self.play.is_some() && core::test_dir().is_none();
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            use orchestrate::Launcher;
            crate::tasks::com_init();
            let seen = items
                .iter()
                .map(|i| {
                    // A script run by powershell.exe cannot be told from any other without a match rule.
                    let known = !i.running_match.trim().is_empty() || i.target.kind == TargetKind::Task || orchestrate::resolve_exe(&i.target).is_some_and(|x| !core::procs::is_generic_host(&x));
                    let on = if known { orchestrate::SilentLauncher.find_running(i).ok().map(|p| p.is_some()) } else { None };
                    (i.id.clone(), on)
                })
                .collect();
            let lim = if !demo && items.iter().any(|i| i.enabled && !i.pending && i.limits.preset != LimitPreset::None) {
                limits::inspect_config_limits(&managed, None).unwrap_or_default()
            } else {
                HashMap::new()
            };
            let _ = tx.send((seen, lim));
            ctx.request_repaint();
        });
        self.live_rx = Some(rx);
    }

    fn toast(&mut self, ctx: &egui::Context, msg: impl Into<String>, tone: Tone, undo: Option<String>) {
        let now = ctx.input(|i| i.time);
        // The newest result says how things stand; only problems stay beside it.
        self.toasts.retain(|x| x.tone == Tone::Red);
        self.toasts.push(Toast { msg: msg.into(), tone, until: now + if undo.is_some() { 10.0 } else { 6.0 }, undo, edit: None });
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
                self.toast(ctx, tf!("无法保存更改。{}", "Couldn't save changes. {}", e), Tone::Red, None);
            }
        }
    }

    /// A change to Windows or the configuration is in progress.
    fn busy(&self) -> bool {
        self.jobs.iter().any(|j| j.writes)
    }

    /// Run `f` on a worker thread in the COM multithreaded apartment, then `done` back in the window.
    /// False when it was not started (a toast says why).
    fn work<R: Send + 'static>(&mut self, ctx: &egui::Context, label: String, writes: bool, f: impl FnOnce() -> R + Send + 'static, done: impl FnOnce(&mut App, &egui::Context, R) + Send + 'static) -> bool {
        if writes && self.old_tray(ctx) {
            return false;
        }
        self.start(ctx, label, writes, writes, f, done)
    }

    /// `finish`: closing the window waits for it.
    fn start<R: Send + 'static>(&mut self, ctx: &egui::Context, label: String, writes: bool, finish: bool, f: impl FnOnce() -> R + Send + 'static, done: impl FnOnce(&mut App, &egui::Context, R) + Send + 'static) -> bool {
        if writes && self.busy() {
            self.toast(ctx, t("正在完成上一项更改，请稍候。", "Finishing the previous change. Wait a moment."), Tone::Yellow, None);
            return false;
        }
        let (tx, rx) = channel::<Done>();
        let c = ctx.clone();
        let h = std::thread::spawn(move || {
            crate::tasks::com_init();
            let r = f();
            let _ = tx.send(Box::new(move |a, ctx| done(a, ctx, r)));
            c.request_repaint();
        });
        if finish {
            let mut w = WRITER.lock().unwrap();
            w.retain(|h| !h.is_finished());
            w.push(h);
        }
        self.jobs.push(Job { label, writes, rx });
        true
    }

    /// Pictures and played scripts only look; a test copy may do everything.
    fn acts(&self) -> bool {
        (self.shot.is_none() && self.play.is_none()) || core::test_dir().is_some()
    }

    /// A tray of another build does not share all locks and fields with this window: nothing is changed
    /// or launched next to it.
    fn old_tray(&mut self, ctx: &egui::Context) -> bool {
        if self.play.is_some() {
            return false;
        }
        self.outdated = outdated();
        let other = crate::tray::find_tray().is_some_and(|(_, same)| !same);
        if other {
            self.outdated = true;
            self.toast(ctx, t("请先重启 LogonLoom 以完成更新。", "Restart LogonLoom to finish updating."), Tone::Yellow, None);
        }
        other
    }

    /// Have the tray, and then this window, run the build on disk.
    fn restart(&mut self, ctx: &egui::Context) {
        self.start(ctx, t("正在重启 LogonLoom…", "Restarting LogonLoom…").into(), false, true, crate::tray::restart_tray, |a, ctx, r| {
            a.upd_run = None;
            a.outdated = outdated();
            if let Err(e) = r {
                a.upd_open = false;
                return a.after_change(ctx, e, Tone::Red, None);
            }
            if core::build_id() == core::disk_build_id() {
                return a.after_change(ctx, t("更新已完成。", "Update complete.").into(), Tone::Green, None);
            }
            use std::os::windows::process::CommandExt;
            let tab = match a.tab {
                Tab::Inventory => "inventory",
                Tab::Managed => "managed",
                Tab::Timeline => "timeline",
                Tab::Scripts => "scripts",
                Tab::History => "history",
                Tab::Settings => "settings",
            };
            match std::process::Command::new(paths::exe()).args(["--ui", &format!("--after={}", std::process::id()), &format!("--tab={tab}")]).creation_flags(0x0800_0000).spawn() {
                Ok(_) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                Err(e) => a.after_change(ctx, e.to_string(), Tone::Red, None),
            }
        });
    }

    fn check_update(&mut self, ctx: &egui::Context) {
        if self.upd_checking || !self.acts() {
            return;
        }
        self.upd_checking = true;
        self.upd_err = None;
        self.work(ctx, t("正在检查更新…", "Checking for updates…").into(), false, update::check, |a, _, r| {
            a.upd_checking = false;
            match r {
                Ok(s) => {
                    a.upd_open = s.available().is_some();
                    a.upd = s;
                }
                Err(e) => a.upd_err = Some(e),
            }
        });
    }

    fn start_update(&mut self, ctx: &egui::Context) {
        let Some(r) = self.upd.available().cloned() else { return };
        if self.upd_run.is_some() || self.busy() || !self.acts() {
            return;
        }
        self.upd_err = None;
        let p = std::sync::Arc::new(update::Progress::default());
        self.upd_run = Some(p.clone());
        let seen = p.clone();
        self.start(ctx, t("正在更新 LogonLoom…", "Updating LogonLoom…").into(), false, true, move || update::install(&r, &p), |a, ctx, r| match r {
            Ok(()) => a.restart(ctx),
            Err(e) => {
                a.upd_run = None;
                a.upd_err = (e != update::CANCELLED).then_some(e);
            }
        });
        *UPDATE.lock().unwrap() = WRITER.lock().unwrap().last().map(|w| (w.thread().id(), seen));
    }

    fn update_window(&mut self, ctx: &egui::Context) {
        use std::sync::atomic::Ordering;
        // One dialog at a time: what is being edited comes first.
        if !self.upd_open || self.editor.is_some() || self.detect.is_some() || self.script_ed.is_some() || self.take.is_some() || self.confirm.is_some() {
            return;
        }
        let Some(r) = self.upd.available().cloned() else {
            self.upd_open = false;
            return;
        };
        let (mut go, mut later, mut skip) = (false, false, false);
        let run = self.upd_run.clone();
        let resp = dialog("update", ctx, 460.0, |ui| {
            ui.label(sbt(t("LogonLoom 有可用更新", "An update is available for LogonLoom"), 17.0, TEXT()));
            ui.add_space(4.0);
            ui.label(txt(tf!("版本 {}（当前为 {}）· {}", "Version {} (you have {}) · {}", r.version, crate::VERSION, fmt_mb(r.size)), 12.0, TEXT3()));
            let notes = update::notes_for(&r.notes, core::english());
            if !notes.is_empty() {
                ui.add_space(14.0);
                egui::ScrollArea::vertical().auto_shrink([false, true]).max_height((ctx.content_rect().height() - 300.0).clamp(80.0, 260.0)).show(ui, |ui| {
                    ui.set_width(ui.available_width() - 14.0);
                    release_notes(ui, &notes);
                });
            }
            ui.add_space(16.0);
            if let Some(p) = &run {
                let done = p.done.load(Ordering::Relaxed);
                let installing = p.installing.load(Ordering::Relaxed) || done >= r.size;
                ui.label(txt(if installing { t("正在安装并重启 LogonLoom…", "Installing and restarting LogonLoom…").into() } else { tf!("正在下载 {} / {}", "Downloading {} of {}", fmt_mb(done), fmt_mb(r.size)) }, 12.0, TEXT2()));
                ui.add_space(6.0);
                let (bar, _) = ui.allocate_exact_size(vec2(ui.available_width(), 4.0), Sense::hover());
                let part = ui.ctx().animate_value_with_time(Id::new("update-part"), (done as f32 / r.size.max(1) as f32).min(1.0), 0.15);
                ui.painter().rect_filled(bar, 2, BORDER());
                ui.painter().rect_filled(Rect::from_min_size(bar.min, vec2(bar.width() * part, 4.0)), 2, ACCENT());
                ui.add_space(16.0);
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(60));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_enabled_ui(!installing, |ui| {
                        if button(ui, t("取消", "Cancel")).clicked() {
                            p.cancel.store(true, Ordering::Relaxed);
                        }
                    });
                });
                return;
            }
            ui.label(txt(if let Some(e) = &self.upd_err { e.as_str() } else { t("LogonLoom 将自动重启。正在运行的应用不受影响。", "LogonLoom restarts automatically. Running apps aren't affected.") }, 12.0, if self.upd_err.is_some() { DANGER() } else { TEXT3() }));
            ui.add_space(16.0);
            ui.horizontal(|ui| {
                if self.upd.skipped != r.version && press(ui, egui::Button::new(txt(t("跳过此版本", "Skip this version"), 13.0, TEXT2())).frame_when_inactive(false)).clicked() {
                    skip = true;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    go = primary_button(ui, if self.upd_err.is_some() { t("重试", "Try again") } else { t("立即更新", "Update now") }).clicked();
                    later = button(ui, t("稍后", "Later")).clicked();
                });
            });
        });
        if go {
            self.start_update(ctx);
        } else if skip {
            self.upd_open = false;
            let v = r.version.clone();
            match update::Status::change(|s| s.skipped = v) {
                Ok(s) => self.upd = s,
                Err(e) => self.toast(ctx, e, Tone::Red, None),
            }
        } else if run.is_none() && (later || resp.should_close()) {
            self.upd_open = false;
            self.upd_err = None;
        }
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
        // A played script never changes Windows.
        if self.play.is_some() && core::test_dir().is_none() {
            return;
        }
        self.work(ctx, label.into(), true, f, |a, ctx, r| match r {
            Ok(s) => a.after_change(ctx, s, Tone::Green, None),
            Err(e) => a.after_change(ctx, e, Tone::Red, None),
        });
    }

    /// Launch all managed items (or only these), in a process of its own so closing the window does not stop it.
    fn launch(&mut self, ctx: &egui::Context, ids: Vec<String>) {
        use std::os::windows::process::CommandExt;
        // A played script never starts programs.
        if self.old_tray(ctx) || self.play.is_some() {
            return;
        }
        if crate::elevate::raised() {
            self.toast(ctx, crate::tray::raised_text(), Tone::Yellow, None);
            return;
        }
        if self.active.is_some() {
            self.toast(ctx, t("上一次启动仍在进行。", "The previous launch is still in progress."), Tone::Yellow, None);
            return;
        }
        let run_id = format!("{}-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"), &core::new_id()[..6]);
        match std::process::Command::new(paths::exe()).arg("--launch-managed").arg(format!("--run-id={run_id}")).args(ids).creation_flags(0x0800_0000).spawn() {
            Ok(mut child) => {
                self.run_sel = Some(run_id.clone());
                self.tl_sel = None;
                self.active = Some((run_id.clone(), 0.0));
                self.work(ctx, t("正在启动应用…", "Starting apps…").into(), false, move || child.wait().is_ok_and(|s| s.success()), move |a, ctx, ok| {
                    a.active = None;
                    a.live_for = None;
                    a.runs = orchestrate::recent_runs(30);
                    if !a.runs.iter().any(|r| r.run_id == run_id) {
                        a.run_sel = None;
                        return a.toast(ctx, t("未找到此次启动的记录。有关详细信息，请查看日志。", "No record of this launch was found. Check the log for details."), Tone::Red, None);
                    }
                    if !ok {
                        a.toast(ctx, t("部分应用未能启动。请在“启动时间线”中查看详细信息。", "Some apps couldn't start. See Timeline for details."), Tone::Red, None);
                    } else {
                        a.toast(ctx, t("所有应用均已启动。", "All apps started."), Tone::Green, None);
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
                self.toast(ctx, tf!("无法保存更改。{}", "Couldn't save changes. {}", e), Tone::Red, None);
            }
        }
        core::set_english(self.cfg.english);
    }

    /// A dialog or menu is open, and the page behind it gets no keys.
    fn covered(&self, ctx: &egui::Context) -> bool {
        self.editor.is_some() || self.detect.is_some() || self.picker.is_some() || self.script_ed.is_some() || self.take.is_some() || self.confirm.is_some() || self.upd_open || egui::Popup::is_any_open(ctx)
    }

    /// Nothing is being typed and nothing covers the page: single keys mean the list.
    fn keys_free(&self, ctx: &egui::Context) -> bool {
        ctx.memory(|m| m.focused()).is_none() && !self.covered(ctx)
    }

    /// ↑ / ↓ as -1 / +1, unless a dialog is open or something other than the search box has the focus.
    fn arrow(&self, ctx: &egui::Context) -> i32 {
        let free = ctx.memory(|m| m.focused()).is_none_or(|f| f == Id::new("search"));
        if !free || self.covered(ctx) {
            return 0;
        }
        ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) as i32 - i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) as i32)
    }

    fn after_change(&mut self, ctx: &egui::Context, msg: String, tone: Tone, undo: Option<String>) {
        self.toast(ctx, msg, tone, undo);
        self.refresh_all(ctx, false);
    }

    /// Ctrl+F search · F5 / Ctrl+R rescan · Ctrl+1..6 pages · Ctrl+Z undo · Esc closes what is open, then
    /// clears the search.
    fn shortcuts(&mut self, ctx: &egui::Context) {
        use egui::{Key, Modifiers};
        if self.covered(ctx) {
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
        for (k, tab) in [(Key::Num1, Tab::Inventory), (Key::Num2, Tab::Managed), (Key::Num3, Tab::Timeline), (Key::Num4, Tab::Scripts), (Key::Num5, Tab::History), (Key::Num6, Tab::Settings)] {
            if hit(Modifiers::COMMAND, k) {
                self.tab = tab;
            }
        }
        if ctx.memory(|m| m.focused()).is_none() && hit(Modifiers::COMMAND, Key::Z) {
            match self.undo_stack.last().cloned() {
                Some(op) => self.undo(ctx, op),
                None => self.toast(ctx, t("没有可撤销的更改。如需撤销更早的更改，请前往“更改历史记录”。", "Nothing to undo. For earlier changes, go to Change history."), Tone::Gray, None),
            }
        }
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            match self.tab {
                Tab::Inventory if self.selected.take().is_none() => self.filter.clear(),
                Tab::Timeline => self.tl_sel = None,
                Tab::History => self.hist_open = None,
                _ => {}
            }
        }
    }

    fn problems(&self) -> usize {
        self.scan.as_ref().map(|s| s.entries.iter().filter(|e| e.tier != Tier::Windows && is_problem(e) && !(self.hide_services && e.kind == SourceKind::Service)).count()).unwrap_or(0)
    }
}

impl eframe::App for App {
    fn on_exit(&mut self) {
        // A download stops with the window; an installation that has begun is finished first.
        if let Some(p) = &self.upd_run {
            p.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
        if pal::is_glass() { [0.0; 4] } else { BG().to_normalized_gamma_f32() }
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        if let Some(p) = self.play.as_mut() {
            p.feed(ctx, raw);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let dark = ui.visuals().dark_mode;
        pal::set_dark(dark);
        if self.material != Some(dark) {
            self.material = Some(dark);
            material_follows(dark);
        }
        if let Some(p) = &self.play {
            // From in here: a repaint asked for in the input hook is forgotten.
            ctx.request_repaint_after(p.next.saturating_duration_since(std::time::Instant::now()));
        }
        let play_acts: Vec<Vec<String>> = self
            .play
            .as_mut()
            .map(|p| p.actions.drain(..).collect())
            .unwrap_or_default();
        for act in play_acts {
            self.run_play_action(&ctx, &act);
        }
        let now = ctx.input(|i| i.time);
        // Back in the window: whatever the tray or another program did meanwhile should be there.
        let focused = ctx.input(|i| i.focused);
        if focused && !self.focused && self.shot.is_none() {
            match asked_for() {
                GO_TIMELINE => {
                    self.tab = Tab::Timeline;
                    self.run_sel = None;
                    self.tl_sel = None;
                }
                GO_UPDATE => self.upd_open = true,
                GO_SCRIPTS => self.tab = Tab::Scripts,
                _ => {}
            }
            self.reload();
            self.check_scripts(&ctx);
            self.live_for = None;
            if self.scan_rx.is_none() && self.scanned_at.is_some_and(|s| s.elapsed().as_secs() > 60) {
                self.start_scan(&ctx, false);
            }
        }
        self.focused = focused;
        if self.rescan_at.is_some_and(|at| now >= at) && self.scan_rx.is_none() && !self.busy() {
            self.start_scan(&ctx, false);
        }
        // Follow a run started here while it goes on.
        if let Some((id, at)) = self.active.as_mut() {
            if now - *at > 0.45 {
                *at = now;
                if let Some(r) = orchestrate::load_run(id) {
                    match self.runs.iter_mut().find(|x| x.run_id == r.run_id) {
                        Some(x) => *x = r,
                        None => self.runs.insert(0, r),
                    }
                }
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(500));
        }
        if matches!(self.tab, Tab::Managed | Tab::Timeline) && self.live_for != Some(self.tab) {
            self.live_for = Some(self.tab);
            self.check_live(&ctx);
        }
        if let Some(Ok((m, lim))) = self.live_rx.as_ref().map(|rx| rx.try_recv()) {
            self.live = m;
            self.live_limits = lim;
            self.live_rx = None;
        }
        if let Some(Ok(m)) = self.scripts_rx.as_ref().map(|rx| rx.try_recv()) {
            self.reports = m;
            self.scripts_rx = None;
        }
        if let Some(rx) = &self.scan_rx {
            let got = rx.try_recv();
            if matches!(got, Err(std::sync::mpsc::TryRecvError::Disconnected)) {
                self.scan_rx = None;
                self.toast(&ctx, t("无法加载启动应用，请刷新重试。", "Couldn't load startup apps. Refresh to try again."), Tone::Red, None);
            } else if let Ok((r, ti, tp)) = got {
                if self.shot.is_some() {
                    let _ = std::fs::write(self.shot.as_ref().unwrap().dir.join("timing.txt"), format!("scan done {} ms after start (scan itself {} ms)\n", STARTED.get().map(|s| s.elapsed().as_millis()).unwrap_or(0), r.took_ms));
                }
                self.set_scan(r, ti, tp);
                self.scan_rx = None;
                if self.shot.is_some() && self.selected.is_none() {
                    self.selected = self.scan.as_ref().and_then(|s| s.entries.iter().find(|e| e.tier == Tier::Mine && e.managed).or(s.entries.first())).map(|e| e.id.clone());
                }
            }
        }
        self.finish_jobs(&ctx);
        self.shortcuts(&ctx);
        self.sidebar(ui, &ctx);
        // On the material the page is a sheet with one round corner, its right and bottom edge out of sight.
        let sheet = if pal::is_glass() {
            Frame::new().corner_radius(egui::CornerRadius { nw: 8, ..Default::default() }).stroke(Stroke::new(1.0, BORDER())).outer_margin(Margin { left: 0, right: -2, top: 0, bottom: -2 })
        } else {
            Frame::new()
        };
        egui::CentralPanel::default().frame(sheet.fill(BG()).inner_margin(Margin { left: 28, right: 28, top: 22, bottom: 16 })).show(ui, |ui| {
            if self.tab != Tab::Settings {
                self.banner(ui, &ctx);
            }
            match self.tab {
                Tab::Inventory => self.inventory(ui, &ctx),
                Tab::Managed => self.managed_tab(ui, &ctx),
                Tab::Timeline => self.timeline(ui, &ctx),
                Tab::Scripts => self.scripts_tab(ui, &ctx),
                Tab::History => self.history_tab(ui, &ctx),
                Tab::Settings => self.settings(ui, &ctx),
            }
        });
        self.dropped(&ctx);
        self.picker_window(&ctx);
        self.editor_window(&ctx);
        self.detect_window(&ctx);
        self.script_window(&ctx);
        self.take_window(&ctx);
        self.confirm_window(&ctx);
        self.update_window(&ctx);
        self.toasts_ui(&ctx);
        self.shot_step(&ctx);
    }
}

// ================================================================ shell: sidebar, banner, toasts

/// Also says how far it is pushed down.
fn nav_item(ui: &mut egui::Ui, icon: char, label: &str, selected: bool, badge: Option<(String, Tone)>) -> (egui::Response, f32) {
    let (resp, down) = feel(ui, Feel::Tile, |ui| {
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::click());
        nav_paint(ui, rect, &resp, icon, label, selected, badge);
        resp
    });
    (resp.on_hover_cursor(egui::CursorIcon::PointingHand), down)
}

fn nav_paint(ui: &egui::Ui, rect: Rect, resp: &egui::Response, icon: char, label: &str, selected: bool, badge: Option<(String, Tone)>) {
    let p = ui.painter();
    let hover = ui.ctx().animate_bool_with_time(resp.id.with("hover"), resp.hovered(), 0.08);
    if selected {
        p.rect_filled(rect, 6, SELECTED());
    } else if hover > 0.0 {
        p.rect_filled(rect, 6, HOVER().gamma_multiply(hover));
    }
    if resp.has_focus() {
        p.rect_stroke(rect, 6, Stroke::new(1.5, ACCENT()), StrokeKind::Inside);
    }
    p.text(rect.left_center() + vec2(14.0, 0.0), Align2::LEFT_CENTER, icon, FontId::new(15.0, icons()), if selected { ACCENT() } else { TEXT2() });
    p.text(
        rect.left_center() + vec2(40.0, 0.0),
        Align2::LEFT_CENTER,
        label,
        FontId::new(13.0, if selected { semibold() } else { FontFamily::Proportional }),
        if selected { TEXT() } else { TEXT2() },
    );
    if let Some((b, tone)) = badge {
        if b.is_empty() {
            paint_mark(p, rect.right_center() - vec2(14.0, 0.0), tone, 3.5);
        } else {
            let col = if tone == Tone::Gray { TEXT3() } else { tone.solid() };
            let r = p.text(rect.right_center() - vec2(10.0, 0.0), Align2::RIGHT_CENTER, b, FontId::new(12.0, semibold()), col);
            // A state, not a count: a mark says so without the colour.
            if tone != Tone::Gray {
                paint_mark(p, r.left_center() - vec2(9.0, 0.0), tone, 3.0);
            }
        }
    }
}

impl App {
    fn sidebar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let problems = self.problems();
        let managed_n = self.managed.items.len();
        let bad = self.bad_now();
        let bad_s = self.bad_scripts();
        let script_mark = bad_s.iter().max().map(|w| (bad_s.len().to_string(), script_tone(*w)));
        let mut to_logon = false;
        let logon = self.last_logon().filter(|r| managed_n > 0 && !r.last.is_empty()).map(|r| {
            let at = r.base_at.map(|b| if b.date_naive() == chrono::Local::now().date_naive() { tf!("上次登录：今天 {}", "Last sign-in: today {}", b.format("%H:%M")) } else { tf!("上次登录：{}", "Last sign-in: {}", b.format("%m-%d %H:%M")) }).unwrap_or_default();
            let n_bad = r.last.values().filter(|s| s.is_bad()).count();
            let n_ok = r.last.values().filter(|s| matches!(s, ItemState::Ready | ItemState::Started | ItemState::AlreadyRunning)).count();
            let secs = match (r.base_at, r.finished_at) {
                (Some(b), Some(f)) => format!(" · {}", fmt_secs((f - b).num_milliseconds() as f64 / 1000.0)),
                _ => String::new(),
            };
            match (n_bad, bad) {
                                // "Ready" is what a ready condition says; without one it is known only that they started.
                (0, _) if r.last.values().all(|s| *s == ItemState::Ready) => (Tone::Green, at, tf!("{} 个应用均已就绪{}", "All {} apps ready{}", n_ok, secs)),
                (0, _) => (Tone::Green, at, tf!("{} 个应用均已启动{}", "All {} apps started{}", n_ok, secs)),
                // Tried again since, and fine now.
                (n, 0) => (Tone::Gray, at, tf!("{} 个问题已解决", "{} issues resolved", n)),
                (n, _) => (Tone::Red, at, tf!("{} 个应用需要注意", "{} apps need attention", n)),
            }
        });
        let resp = egui::Panel::left("nav").exact_size(if ctx.content_rect().width() < 960.0 { 192.0 } else { 208.0 }).resizable(false).show_separator_line(!pal::is_glass()).frame(Frame::new().fill(SIDEBAR()).inner_margin(Margin { left: 12, right: 12, top: 18, bottom: 14 })).show(ui, |ui| {
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(30.0, 30.0), Sense::hover());
                let logo = self.logo.get_or_insert_with(|| {
                    let img = egui::ColorImage::from_rgba_unmultiplied([90, 90], &crate::icon::render(90, false));
                    ctx.load_texture("logo", img, egui::TextureOptions::LINEAR)
                });
                ui.painter().image(logo.id(), r, Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.label(sbt("LogonLoom", 15.0, TEXT()));
                    ui.label(txt(t("启动应用管理", "Startup app manager"), 11.0, TEXT3()));
                });
            });
            ui.add_space(22.0);
            ui.spacing_mut().item_spacing.y = 2.0;
            let task_mark = match () {
                _ if !self.task_known => None,
                _ if self.task_problem.is_some() => Some((String::new(), Tone::Red)),
                _ if !self.task_installed => Some((String::new(), Tone::Yellow)),
                _ => None,
            };
            let items = [
                (Tab::Inventory, I_LIST, t("启动应用", "Startup apps"), (problems > 0).then(|| (problems.to_string(), Tone::Yellow))),
                (Tab::Managed, I_FLOW, t("启动计划", "Startup plan"), (managed_n > 0).then(|| (managed_n.to_string(), Tone::Gray))),
                (Tab::Timeline, I_CLOCK, t("启动时间线", "Timeline"), (bad > 0).then(|| (bad.to_string(), Tone::Red))),
                (Tab::Scripts, I_SCRIPT, t("我的脚本", "My scripts"), script_mark),
                (Tab::History, I_HISTORY, t("更改历史记录", "Change history"), None),
                (Tab::Settings, I_SETTINGS, t("设置", "Settings"), task_mark),
            ];
            let (mut bar, mut pushed) = (None, 0.0f32);
            for (n, (tab, icon, label, badge)) in items.into_iter().enumerate() {
                let selected = self.tab == tab;
                let (r, down) = nav_item(ui, icon, label, selected, badge);
                let r = r.on_hover_text(format!("Ctrl+{}", n + 1));
                if down.abs() > pushed.abs() {
                    pushed = down;
                }
                if selected {
                    bar = Some(r.rect);
                }
                if r.clicked() {
                    self.tab = tab;
                    ui.ctx().request_repaint();
                }
            }
            // One bar for the whole list: it shrinks with the item being pushed, and once let go travels to the page chosen.
            if let Some(r) = bar {
                let y = r.center().y;
                let [a, b] = glide(ui.ctx(), Id::new("nav-bar"), [y - 8.0, y + 8.0], 0.5, true);
                let (a, b, x) = (a + 3.5 * pushed, b - 3.5 * pushed, r.left() + 1.5 * pushed);
                ui.painter().rect_filled(Rect::from_min_max(egui::pos2(x, a), egui::pos2(x + 3.0, b)), 2, ACCENT());
            }
            ui.with_layout(Layout::bottom_up(Align::LEFT), |ui| {
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.horizontal(|ui| {
                    ui.set_min_height(16.0);
                    ui.add_space(14.0);
                    match &self.scan {
                        _ if !self.jobs.is_empty() => {
                            ui.label(txt(&self.jobs.last().unwrap().label, 11.0, TEXT2()));
                        }
                        Some(_) if self.scan_rx.is_some() => {
                            ui.label(txt(t("正在更新…", "Updating…"), 11.0, TEXT3()));
                        }
                        Some(_) => {}
                        None => {
                            ui.label(txt(t("正在加载…", "Loading…"), 11.0, TEXT3()));
                        }
                    }
                    if self.scan_rx.is_some() || !self.jobs.is_empty() {
                        ui.with_layout(Layout::right_to_left(Align::Center), busy_mark);
                    }
                });
                // How the last logon went, without having to look for it.
                if let Some((tone, at, what)) = &logon {
                    let paint = |ui: &mut egui::Ui| {
                        let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 46.0), Sense::click());
                        if resp.hovered() || resp.has_focus() {
                            ui.painter().rect_filled(r, 6, HOVER());
                        }
                        paint_mark(ui.painter(), r.left_top() + vec2(21.0, 14.0), *tone, 3.5);
                        ui.painter().text(r.left_top() + vec2(40.0, 14.0), Align2::LEFT_CENTER, at, FontId::new(12.0, FontFamily::Proportional), TEXT2());
                        ui.painter().text(r.left_top() + vec2(40.0, 32.0), Align2::LEFT_CENTER, what, FontId::new(11.0, FontFamily::Proportional), if *tone == Tone::Red { DANGER() } else { TEXT3() });
                        resp
                    };
                    to_logon = feel(ui, Feel::Tile, paint).0.on_hover_cursor(egui::CursorIcon::PointingHand).clicked();
                }
                if let Some(v) = self.upd.offered().map(|r| r.version.clone()) {
                    let paint = |ui: &mut egui::Ui| {
                        let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 48.0), Sense::click());
                        let p = ui.painter();
                        p.rect_filled(r, 8, SELECTED());
                        if resp.hovered() {
                            p.rect_filled(r, 8, HOVER());
                        }
                        if resp.has_focus() {
                            p.rect_stroke(r, 8, Stroke::new(1.5, ACCENT()), StrokeKind::Inside);
                        }
                        p.text(r.left_center() + vec2(14.0, 0.0), Align2::LEFT_CENTER, I_UPDATE, FontId::new(15.0, icons()), ACCENT());
                        p.text(r.left_top() + vec2(40.0, 16.0), Align2::LEFT_CENTER, t("有可用更新", "Update available"), FontId::new(12.0, semibold()), TEXT());
                        p.text(r.left_top() + vec2(40.0, 33.0), Align2::LEFT_CENTER, format!("LogonLoom {v}"), FontId::new(11.0, FontFamily::Proportional), TEXT3());
                        resp
                    };
                    if feel(ui, Feel::Tile, paint).0.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        self.upd_open = true;
                    }
                }
            });
        });
        if to_logon {
            self.tab = Tab::Timeline;
            self.run_sel = None;
            self.tl_sel = None;
        }
        if !pal::is_glass() {
            let r = resp.response.rect;
            ui.painter().vline(r.right(), r.y_range(), Stroke::new(1.0, BORDER()));
        }
    }

    fn banner(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if self.outdated && self.upd_run.is_none() {
            let mut go = false;
            let (bg, border, fg) = Tone::Yellow.colors();
            Frame::new().fill(bg).stroke(Stroke::new(1.0, border)).corner_radius(8).inner_margin(Margin::symmetric(14, 10)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(ico(I_WARN, 14.0, WARNING()));
                    ui.label(txt(t("重启 LogonLoom 以完成更新。正在运行的应用不受影响。", "Restart LogonLoom to finish updating. Running apps aren't affected."), 13.0, fg));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        go = button(ui, t("立即重启", "Restart now")).clicked();
                    });
                });
            });
            ui.add_space(14.0);
            if go && self.jobs.is_empty() {
                self.restart(ctx);
            }
        }
        // Screenshots are often taken from a development build, where "points elsewhere" is expected.
        if !self.task_known || self.shot.is_some() || self.play.is_some() || (self.task_installed && self.task_problem.is_none()) {
            return;
        }
        // Nothing to start: nothing is broken. Settings still shows the state.
        if self.managed.items.is_empty() {
            return;
        }
        let msg = self.task_problem.clone().unwrap_or_else(|| t("“登录时启动 LogonLoom”已关闭，启动计划中的应用不会自动启动。", "LogonLoom doesn't start when you sign in, so apps in the startup plan won't start.").into());
        let (bg, border, fg) = Tone::Yellow.colors();
        let mut fix = false;
        Frame::new().fill(bg).stroke(Stroke::new(1.0, border)).corner_radius(8).inner_margin(Margin::symmetric(14, 10)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(ico(I_WARN, 14.0, WARNING()));
                ui.add(egui::Label::new(txt(msg, 13.0, fg)).wrap());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if button(ui, if self.task_installed || self.task_problem.is_some() { t("修复", "Repair") } else { t("打开", "Turn on") }).clicked() {
                        fix = true;
                    }
                });
            });
        });
        ui.add_space(14.0);
        if fix {
            self.change(ctx, t("正在创建登录任务…", "Creating the sign-in task…"), || takeover::install_self_task().map(|_| t("已打开“登录时启动 LogonLoom”。", "LogonLoom now starts when you sign in.").into()));
        }
    }

    fn toasts_ui(&mut self, ctx: &egui::Context) {
        let now = ctx.input(|i| i.time);
        // Under the pointer they stay, so "Undo" never vanishes just before the click.
        if std::mem::take(&mut self.toast_hover) {
            for t in self.toasts.iter_mut() {
                t.until = t.until.max(now + 2.0);
            }
        }
        self.toasts.retain(|t| t.until > now);
        let Some(next) = self.toasts.iter().map(|t| t.until).reduce(f64::min) else { return };
        ctx.request_repaint_after(std::time::Duration::from_secs_f64((next - now).max(0.02)));
        let mut undo: Option<usize> = None;
        let mut edit: Option<usize> = None;
        let mut close: Option<usize> = None;
        let area = egui::Area::new(Id::new("toasts")).anchor(Align2::RIGHT_BOTTOM, vec2(-24.0, -20.0)).order(egui::Order::Foreground).show(ctx, |ui| {
            for (i, toast) in self.toasts.iter().enumerate() {
                Frame::new()
                    .fill(POPUP())
                    .stroke(Stroke::new(1.0, BORDER_STRONG()))
                    .corner_radius(10)
                    .inner_margin(Margin::symmetric(14, 10))
                    .shadow(shadow(6, 18, 36, 110))
                    .show(ui, |ui| {
                        ui.set_max_width(440.0);
                        ui.horizontal(|ui| {
                            let code = match toast.tone {
                                Tone::Red | Tone::Yellow => I_WARN,
                                Tone::Info => I_FLOW,
                                Tone::Gray => I_HISTORY,
                                _ => I_CHECK,
                            };
                            ui.label(ico(code, 13.0, toast.tone.solid()));
                            ui.add(egui::Label::new(txt(&toast.msg, 13.0, TEXT())).wrap());
                            if toast.edit.is_some() && button(ui, t("编辑…", "Edit…")).clicked() {
                                edit = Some(i);
                            }
                            if toast.undo.is_some() && button(ui, t("撤销", "Undo")).clicked() {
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
        self.toast_hover = area.response.contains_pointer();
        if let Some(id) = edit.and_then(|i| self.toasts.remove(i).edit) {
            self.open_editor(&id);
            return;
        }
        if let Some(i) = undo {
            // Stays up until the undo has really happened.
            let op = self.toasts[i].undo.clone().unwrap_or_default();
            self.undo(ctx, op);
        } else if let Some(i) = close {
            self.toasts.remove(i);
        }
    }
}

// ================================================================ inventory

impl App {
    fn inventory(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let narrow = ui.available_width() < 730.0;
        let mut verify = false;
        let mut rescan = false;
        let filter = &mut self.filter;
        let scanning = self.scan_rx.is_some();
        page_header(ui, t("启动应用", "Startup apps"), |ui| {
            ui.add_enabled_ui(!scanning, |ui| {
                rescan = icon_button(ui, I_REFRESH, t("刷新 (F5)", "Refresh (F5)")).clicked();
                verify = button(ui, if self.verified { t("重新验证签名", "Verify again") } else { t("验证签名", "Verify signatures") }).on_hover_text(t("验证每个应用的数字签名，可能需要几秒钟。", "Checks the digital signature of each app. This can take a few seconds.")).clicked();
            });
            let r = field(ui, egui::TextEdit::singleline(filter).id(Id::new("search")).hint_text(if narrow { t("搜索 (Ctrl+F)", "Search (Ctrl+F)") } else { t("搜索启动应用 (Ctrl+F)", "Search startup apps (Ctrl+F)") }).desired_width(if narrow { 200.0 } else { 260.0 }).min_size(vec2(0.0, 28.0)).vertical_align(Align::Center).margin(Margin { left: 30, right: 28, top: 4, bottom: 4 }));

            ui.painter().text(r.rect.left_center() + vec2(10.0, 0.0), Align2::LEFT_CENTER, I_SEARCH, FontId::new(12.0, icons()), TEXT3());
            if !filter.is_empty() {
                let x = Rect::from_center_size(r.rect.right_center() - vec2(14.0, 0.0), vec2(28.0, 28.0));
                if ui.interact(x, Id::new("search_clear"), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    filter.clear();
                }
                ui.painter().text(x.center(), Align2::CENTER_CENTER, I_CLOSE, FontId::new(10.0, icons()), TEXT2());
            }
        });
        if verify {
            self.verified = true;
        }
        if verify || rescan {
            self.refresh_all(ctx, verify);
        }
        let Some(scan) = self.scan.as_ref() else {
            ui.add_space(60.0);
            ui.vertical_centered(|ui| {
                busy_mark(ui);
                ui.label(txt(t("正在加载启动应用…", "Loading startup apps…"), 13.0, TEXT3()));
            });
            return;
        };
        for e in &scan.errors {
            ui.colored_label(DANGER(), e);
        }

        // ---- filters. The numbers always count what the segment would show.
        let is_svc = |e: &StartupEntry| e.kind == SourceKind::Service;
        let mut hide_svc = self.hide_services;
        let (mut n_all, mut n_prob, mut n_man, mut n_svc, mut n_win) = (0, 0, 0, 0, 0);
        for e in &scan.entries {
            n_man += e.managed as usize;
            if e.tier == Tier::Windows {
                n_win += 1;
                continue;
            }
            n_svc += is_svc(e) as usize;
            if !(hide_svc && is_svc(e)) {
                n_all += 1;
                n_prob += is_problem(e) as usize;
            }
        }
        let mut flt = self.inv_filter;
        let mut collapsed = self.collapsed.clone();
        let show_win = !collapsed.contains(&Tier::Windows);
        ui.horizontal(|ui| {
            let items = [
                (tf!("全部 {}", "All {}", n_all), None),
                (tf!("需要注意 {}", "Needs attention {}", n_prob), (n_prob > 0).then_some(WARNING())),
                (tf!("已管理 {}", "Managed {}", n_man), None),
            ];
            let all = [InvFilter::All, InvFilter::Problems, InvFilter::Managed];
            if let Some(i) = segmented(ui, &items, all.iter().position(|x| *x == flt).unwrap_or(0)) {
                flt = all[i];
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 16.0;
                if check(ui, &tf!("Windows 组件 {}", "Windows components {}", n_win), show_win).on_hover_text(t("显示 Windows 自带的组件。这些项目为只读。", "Show built-in Windows components. These are read-only.")).clicked() {
                    if show_win { collapsed.insert(Tier::Windows) } else { collapsed.remove(&Tier::Windows) };
                }
                if check(ui, &tf!("服务 {}", "Services {}", n_svc), !hide_svc).on_hover_text(t("显示在后台运行的 Windows 服务。", "Show services that run in the background.")).clicked() {
                    hide_svc = !hide_svc;
                }
            });
        });
        ui.add_space(10.0);

        // ---- rows
        enum Row {
            Head(Tier, usize, bool),
            Entry(usize),
        }
        let f = self.filter.trim().to_lowercase();
        let searching = !f.is_empty();
        let mut rows: Vec<Row> = vec![];
        let mut found = 0;
        let mut behind_svc = 0;
        for tier in [Tier::Mine, Tier::ThirdParty, Tier::Windows] {
            let mut list: Vec<usize> = vec![];
            for (i, e) in scan.entries.iter().enumerate().filter(|(_, e)| e.tier == tier) {
                let kind_ok = match flt {
                    InvFilter::All => true,
                    InvFilter::Problems => is_problem(e),
                    InvFilter::Managed => e.managed,
                };
                if !kind_ok || (searching && !self.hay.get(i).is_some_and(|h| h.contains(&f))) {
                    continue;
                }
                if hide_svc && is_svc(e) && tier != Tier::Windows {
                    behind_svc += 1;
                    continue;
                }
                list.push(i);
            }
            if list.is_empty() {
                continue;
            }
            if let Some((col, up)) = self.sort {
                let rank = |e: &StartupEntry| match () {
                    _ if e.file == FileState::Missing || e.health == Health::Error => 0,
                    _ if e.health == Health::Warning => 1,
                    _ if e.state != NativeState::Disabled => 2,
                    _ => 3,
                };
                list.sort_by(|a, b| {
                    let (a, b) = (&scan.entries[*a], &scan.entries[*b]);
                    let o = match col {
                        2 => rank(a).cmp(&rank(b)),
                        3 => a.source_label.cmp(&b.source_label),
                        // Unknown publishers last.
                        4 => (a.publisher.is_empty(), a.publisher.to_lowercase()).cmp(&(b.publisher.is_empty(), b.publisher.to_lowercase())),
                        _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                    };
                    if up { o } else { o.reverse() }
                });
            }
            found += list.len();
            // A search looks into folded groups too.
            let folded = !searching && collapsed.contains(&tier);
            rows.push(Row::Head(tier, list.len(), folded));
            if !folded {
                rows.extend(list.into_iter().map(Row::Entry));
            }
        }
        let order: Vec<usize> = rows.iter().filter_map(|r| if let Row::Entry(i) = r { Some(*i) } else { None }).collect();

        let mut action: Option<(String, Act)> = None;
        // What is not on the list any more is not selected any more.
        let mut selected = self.selected.clone().filter(|id| order.iter().any(|i| &scan.entries[*i].id == id));
        let mut scroll_sel = std::mem::take(&mut self.scroll_sel);
        let arrow = self.arrow(ctx);
        if arrow != 0 && !order.is_empty() {
            let i = match selected.as_ref().and_then(|s| order.iter().position(|x| &scan.entries[*x].id == s)) {
                Some(p) => (p as i32 + arrow).clamp(0, order.len() as i32 - 1),
                None => 0,
            };
            selected = Some(scan.entries[order[i as usize]].id.clone());
            scroll_sel = true;
        }
        let pending = &self.pending;
        // A switch moves at once, except where Windows still has to ask: there it moves when it is done.
        let is_on = |e: &StartupEntry| pending.get(&e.id).copied().filter(|_| !e.needs_admin).unwrap_or(e.state == NativeState::Enabled);
        // Space = the switch, Enter = the main thing to do with it (as a double click).
        if self.keys_free(ctx) {
            if let Some(e) = selected.as_ref().and_then(|id| scan.entries.iter().find(|e| &e.id == id)) {
                let hit = |k: egui::Key| ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, k));
                if hit(egui::Key::Space) {
                    action = Some((e.id.clone(), if e.managed { Act::Goto } else if e.can_toggle { Act::Switch(!is_on(e)) } else { Act::Locked }));
                } else if hit(egui::Key::Enter) && (e.managed || e.can_take_over) {
                    action = Some((e.id.clone(), if e.managed { Act::Goto } else { Act::Take }));
                }
            }
        }
        let managed = &self.managed;
        let cfg = &self.cfg;

        // ---- details of the selected entry, docked at the bottom
        let mut table_rect = ui.available_rect_before_wrap();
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
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if icon_button(ui, I_CLOSE, t("关闭 (Esc)", "Close (Esc)")).clicked() {
                                selected = None;
                            }
                            more_menu(ui, TEXT2(), |ui| {
                                if let Some(a) = entry_menu(ui, e, cfg.is_mine(&e.id), is_on(e)) {
                                    action = Some((e.id.clone(), a));
                                }
                            });
                            ui.add_enabled_ui(can_open(e), |ui| {
                                if button(ui, t("打开文件所在的位置", "Open file location")).on_disabled_hover_text(t("找不到程序文件", "Program file not found")).clicked() {
                                    action = Some((e.id.clone(), Act::Open));
                                }
                            });
                            if e.can_toggle && !e.managed {
                                let s = if is_on(e) { t("禁用", "Disable") } else { t("启用", "Enable") };
                                let r = ui.add_enabled_ui(!pending.contains_key(&e.id), |ui| if e.needs_admin { shield_button(ui, s, false).on_hover_text(admin_tip(e)) } else { button(ui, s) }).inner;
                                if r.clicked() {
                                    action = Some((e.id.clone(), Act::Switch(!is_on(e))));
                                }
                            }
                            if e.managed {
                                if primary_button(ui, t("在启动计划中查看", "View in startup plan")).clicked() {
                                    action = Some((e.id.clone(), Act::Goto));
                                }
                            } else if e.can_take_over && primary_button(ui, t("添加到启动计划…", "Add to startup plan…")).clicked() {
                                action = Some((e.id.clone(), Act::Take));
                            } else if cannot_add(e) {
                                ui.add_enabled_ui(false, |ui| button(ui, t("添加到启动计划…", "Add to startup plan…")).on_disabled_hover_text(&e.take_block));
                            }
                            // The name takes what is left.
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.add(egui::Label::new(sbt(&e.name, 17.0, TEXT())).truncate()).on_hover_text(&e.name);
                                if e.managed && !narrow {
                                    ui.add(egui::Label::new(txt(t("由启动计划管理", "Managed by the startup plan"), 12.0, ACCENT())).truncate());
                                }
                            });
                        });
                    });
                    ui.add_space(6.0);
                    // Every field is visible; only a very long command or description is shortened (hover shows all).
                    egui::Grid::new("detail_grid").num_columns(2).min_col_width(64.0).spacing([12.0, 6.0]).show(ui, |ui| {
                        ui.spacing_mut().interact_size.y = 18.0;
                        let row = |ui: &mut egui::Ui, k: &str, v: &str, mono: bool, col: Color32| {
                            ui.label(txt(k, 12.0, TEXT3()));
                            let s = short(v, 420);
                            let rt = if mono { RichText::new(&s).monospace().color(col) } else { txt(&s, 12.0, col) };
                            let r = ui.add(egui::Label::new(rt).wrap().selectable(true));
                            if s != v {
                                r.on_hover_text(v);
                            }
                            ui.end_row();
                        };
                        if !e.health_note.is_empty() {
                            let col = match entry_status(e) {
                                Some((_, tone)) if tone != Tone::Gray => tone.solid(),
                                _ => TEXT2(),
                            };
                            row(ui, t("状态", "Status"), &e.health_note, false, col);
                        }
                        row(ui, t("命令", "Command"), &e.raw_command, true, TEXT());
                        row(ui, t("位置", "Location"), &tf!("{} · {}", "{} · {}", e.source_label, e.location), false, TEXT2());
                        if !e.extra.is_empty() {
                            row(ui, t("详细信息", "Details"), &e.extra, false, TEXT2());
                        }
                        let pubs = if e.signature.is_empty() { e.publisher.clone() } else { format!("{} · {}", e.publisher, e.signature) };
                        if !pubs.trim().is_empty() {
                            row(ui, t("发布者", "Publisher"), &pubs, false, TEXT2());
                        }
                        if !e.can_toggle && !e.toggle_block.is_empty() {
                            row(ui, t("无法更改", "Can't change"), &e.toggle_block, false, TEXT2());
                        }
                    });
                });
            let now = shown.response.rect.height();
            if (now - h).abs() > 0.5 {
                ctx.data_mut(|d| d.insert_temp(key, now));
                ctx.request_discard("detail height");
            }
        }

        // ---- the table
        let mut table = ui.new_child(UiBuilder::new().max_rect(table_rect));
        let ui = &mut table;
        // The first column holds the switch and, where it takes one, the administrator shield.
        let widths: &[f32] = if narrow { &[50.0, 0.0, 108.0, 118.0, 28.0] } else { &[50.0, 0.0, 124.0, 130.0, 170.0, 28.0] };
        let menu_col = widths.len() - 1;
        let mut sort = self.sort;
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            let (hr, _) = ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::hover());
            let hc = split(hr, widths);
            for (n, label) in [(1, t("名称", "Name")), (2, t("状态", "Status")), (3, t("来源", "Source")), (4, t("发布者", "Publisher"))] {
                if n >= menu_col {
                    continue;
                }
                let resp = ui.interact(hc[n], ui.id().with(("sort", n)), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(t("按此列排序", "Sort by this column"));
                let on = sort.filter(|s| s.0 == n);
                let g = ui.painter().text(hc[n].left_center(), Align2::LEFT_CENTER, label, FontId::new(12.0, FontFamily::Proportional), if on.is_some() || resp.hovered() { TEXT() } else { TEXT3() });
                if let Some((_, up)) = on {
                    ui.painter().text(g.right_center() + vec2(6.0, 0.0), Align2::LEFT_CENTER, if up { I_UP } else { I_DOWN }, FontId::new(9.0, icons()), TEXT2());
                }
                if resp.clicked() {
                    sort = match on {
                        None => Some((n, true)),
                        Some((_, true)) => Some((n, false)),
                        Some(_) => None,
                    };
                }
            }
            ui.painter().hline(hr.x_range(), hr.bottom() - 0.5, Stroke::new(1.0, BORDER()));
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for (at_row, row) in rows.iter().enumerate() {
                    let e = match row {
                        Row::Head(tier, n, folded) => {
                            let title = match tier {
                                Tier::Mine => t("我的应用", "My apps"),
                                Tier::ThirdParty => t("其他应用", "Other apps"),
                                Tier::Windows => t("Windows 组件", "Windows components"),
                            };
                            // Groups are told apart by the space above them, not by a band.
                            ui.add_space(if at_row == 0 { 4.0 } else { 20.0 });
                            let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), if searching { Sense::hover() } else { Sense::click() });
                            let p = ui.painter();
                            if resp.hovered() && !searching {
                                p.rect_filled(r.shrink2(vec2(5.0, 1.5)), 6, HOVER());
                            }
                            p.text(r.left_center() + vec2(14.0, 0.0), Align2::LEFT_CENTER, if *folded { I_CHEV_R } else { I_CHEV_D }, FontId::new(10.0, icons()), TEXT3());
                            let g = p.text(r.left_center() + vec2(32.0, 0.0), Align2::LEFT_CENTER, title, FontId::new(13.0, semibold()), TEXT());
                            p.text(g.right_center() + vec2(8.0, 0.0), Align2::LEFT_CENTER, n.to_string(), FontId::new(12.0, FontFamily::Proportional), TEXT3());
                            if resp.clicked() {
                                if *folded { collapsed.remove(tier) } else { collapsed.insert(*tier) };
                            }
                            continue;
                        }
                        Row::Entry(i) => &scan.entries[*i],
                    };
                    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 38.0), Sense::hover());
                    // By entry, not by place: an open menu stays when the details open or the list changes.
                    let resp = ui.interact(rect, Id::new(("entry", &e.id)), Sense::click());
                    let sel = selected.as_deref() == Some(e.id.as_str());
                    if scroll_sel && sel {
                        ui.scroll_to_rect(rect.expand2(vec2(0.0, 38.0)), None);
                    }
                    // A menu closes when its row is left out, even for the one pass in which the details, just
                    // opened, do not know their height yet.
                    if !ui.is_rect_visible(rect) && !egui::Popup::is_id_open(ctx, egui::Popup::default_response_id(&resp)) {
                        continue;
                    }
                    let hover = ui.rect_contains_pointer(rect);
                    let p = ui.painter();
                    if !matches!(rows.get(at_row + 1), Some(Row::Head(..))) {
                        p.hline(egui::Rangef::new(rect.left() + 74.0, rect.right()), rect.bottom() - 0.5, Stroke::new(1.0, BORDER()));
                    }
                    if sel || hover {
                        p.rect_filled(rect.shrink2(vec2(5.0, 1.5)), 6, if sel { SELECTED() } else { HOVER() });
                    }
                    let c = split(rect, widths);
                    // Right-click: the same menu as ⋯.
                    resp.context_menu(|ui| {
                        if let Some(a) = entry_menu(ui, e, cfg.is_mine(&e.id), is_on(e)) {
                            action = Some((e.id.clone(), a));
                        }
                    });
                    // The whole cell is the switch, not just its 36×20 points.
                    let on = is_on(e);
                    if e.managed {
                        // Not "off": LogonLoom starts it. A badge, not a grey switch.
                        cell(ui, c[0], |ui| {
                            if managed_badge(ui).on_hover_text(t("由启动计划管理。在启动计划中查看。", "Managed by the startup plan. View it there.")).clicked() {
                                action = Some((e.id.clone(), Act::Goto));
                            }
                        });
                    } else if e.can_toggle {
                        let hit = ui.interact(Rect::from_min_max(egui::pos2(rect.left(), rect.top()), egui::pos2(c[0].right() + 6.0, rect.bottom())), ui.id().with(("switch", &e.id)), Sense::click());
                        let at = Rect::from_min_size(egui::pos2(c[0].left(), rect.center().y - 10.0), vec2(36.0, 20.0));
                        let waiting = pending.contains_key(&e.id);
                        let mark = egui::pos2(at.right() + 10.0, at.center().y);
                        if e.needs_admin && waiting {
                            // A child of its own: it takes no room in the list.
                            busy_mark(&mut ui.new_child(egui::UiBuilder::new().max_rect(Rect::from_center_size(mark, vec2(14.0, 14.0)))));
                        } else if e.needs_admin {
                            ui.painter().text(mark, Align2::CENTER_CENTER, I_SHIELD, FontId::new(11.0, icons()), if hit.hovered() { TEXT2() } else { TEXT3() });
                        }
                        let hit = if e.needs_admin { hit.on_hover_text(admin_tip(e)) } else { hit };
                        if paint_switch(ui, at, hit, on, !(e.needs_admin && waiting)).clicked() && !waiting {
                            action = Some((e.id.clone(), Act::Switch(!on)));
                        }
                    } else {
                        cell(ui, c[0], |ui| {
                            let r = locked_switch(ui, on);
                            let r = if e.toggle_block.is_empty() { r } else { r.on_hover_text(&e.toggle_block) };
                            if r.clicked() {
                                action = Some((e.id.clone(), Act::Locked));
                            }
                        });
                    }
                    cell(ui, c[1], |ui| {
                        let tag = e.managed.then(|| managed.items.iter().find(|i| i.entry_id().as_ref() == Some(&e.id)).map(|i| tf!("· 启动计划（{}）", "· Startup plan ({})", group_title(i.group).0)).unwrap_or_else(|| t("· 启动计划", "· Startup plan").into()));
                        let name = RichText::new(&e.name).size(13.0).color(if e.tier == Tier::Windows { TEXT2() } else { TEXT() });
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let reserve = if tag.is_some() { 110.0 } else { 0.0 };
                        ui.scope(|ui| {
                            ui.set_max_width((ui.available_width() - reserve).max(40.0));
                            ui.add(egui::Label::new(name).truncate()).on_hover_text(&e.raw_command);
                        });
                        if let Some(tag) = tag {
                            if link(ui, &tag, ACCENT()).on_hover_text(t("在启动计划中查看", "View in startup plan")).clicked() {
                                action = Some((e.id.clone(), Act::Goto));
                            }
                        }
                    });
                    if let Some((s, tone)) = entry_status(e) {
                        cell(ui, c[2], |ui| {
                            // "Off" is not news: no mark.
                            let r = if tone == Tone::Gray { ui.label(txt(s, 12.0, TEXT3())) } else { status(ui, s, tone) };
                            if !e.health_note.is_empty() {
                                r.on_hover_text(&e.health_note);
                            }
                        });
                    }
                    cell(ui, c[3], |ui| {
                        ui.add(egui::Label::new(txt(&e.source_label, 12.0, TEXT2())).truncate()).on_hover_text(&e.location);
                    });
                    if !narrow {
                        cell(ui, c[4], |ui| {
                            if !e.signature.is_empty() {
                                let good = e.signature == t("已签名", "Signed");
                                ui.label(ico(if good { I_CHECK } else { I_WARN }, 11.0, if good { SUCCESS() } else { WARNING() })).on_hover_text(&e.signature);
                            }
                            ui.add(egui::Label::new(txt(if e.publisher.is_empty() { "—" } else { &e.publisher }, 12.0, if e.publisher.is_empty() { TEXT3() } else { TEXT2() })).truncate());
                        });
                    }
                    cell(ui, c[menu_col], |ui| {
                        more_menu(ui, if hover || sel { TEXT2() } else { TEXT3() }, |ui| {
                            if let Some(a) = entry_menu(ui, e, cfg.is_mine(&e.id), is_on(e)) {
                                action = Some((e.id.clone(), a));
                            }
                        });
                    });
                    if resp.double_clicked() && e.managed {
                        action = Some((e.id.clone(), Act::Goto));
                    } else if (resp.clicked() || resp.secondary_clicked()) && !sel {
                        // A second click keeps it selected; Esc or × closes the details.
                        selected = Some(e.id.clone());
                        // The details may open on top of this row.
                        self.scroll_sel = true;
                        ui.ctx().request_repaint();
                    }
                }
                if found == 0 {
                    ui.add_space(36.0);
                    ui.vertical_centered(|ui| {
                        ui.label(txt(if searching { tf!("未找到“{}”的结果", "No results for “{}”", short(self.filter.trim(), 40)) } else { t("未找到结果", "No results found").into() }, 13.0, TEXT3()));
                        if behind_svc == 0 && (searching || flt != InvFilter::All) {
                            ui.add_space(8.0);
                            if button(ui, match (searching, flt != InvFilter::All) {
                                (true, true) => t("清除搜索和筛选", "Clear search and filters"),
                                (true, _) => t("清除搜索", "Clear search"),
                                _ => t("清除筛选", "Clear filters"),
                            }).clicked() {
                                action = Some((String::new(), Act::ClearFilters));
                            }
                        }
                    });
                }
                if searching && (found > 0 || behind_svc > 0) {
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.add_space(16.0);
                        ui.label(txt(tf!("{} 个结果", "{} results", found), 12.0, TEXT3()));
                        if behind_svc > 0 && link(ui, &tf!("显示服务中的另外 {} 个结果", "Show {} more results in services", behind_svc), ACCENT()).clicked() {
                            action = Some((String::new(), Act::ShowServices));
                        }
                    });
                    ui.add_space(10.0);
                }
            });
        });
        self.sort = sort;
        self.inv_filter = flt;
        self.hide_services = hide_svc;
        self.selected = selected;
        self.collapsed = collapsed;
        if let Some((id, what)) = action {
            self.entry_action(ctx, &id, what);
        }
    }

    fn entry_action(&mut self, ctx: &egui::Context, id: &str, what: Act) {
        match what {
            Act::ClearFilters => {
                self.filter.clear();
                self.inv_filter = InvFilter::All;
                self.hide_services = false;
                return;
            }
            Act::ShowServices => {
                self.hide_services = false;
                return;
            }
            _ => {}
        }
        let Some(e) = self.scan.as_ref().and_then(|s| s.entries.iter().find(|x| x.id == id)).cloned() else { return };
        match what {
            Act::Switch(on) => self.switch_entry(ctx, e, on),
            Act::Mine => {
                let was = self.cfg.is_mine(&e.id);
                self.set_cfg(ctx, |c| {
                    c.mine_ids.retain(|x| x != &e.id);
                    if !was {
                        c.mine_ids.push(e.id.clone());
                    }
                });
                // Only the group changes; no need to scan Windows for that.
                let mine = self.cfg.is_mine(&e.id);
                if let Some(x) = self.scan.as_mut().and_then(|s| s.entries.iter_mut().find(|x| x.id == id)) {
                    if mine {
                        x.tier = Tier::Mine;
                    } else {
                        // Which group it goes back to is the scanner's decision.
                        x.tier = Tier::ThirdParty;
                    }
                }
                self.selected = Some(e.id.clone());
                self.scroll_sel = true;
                self.rescan_soon(ctx);
            }
            Act::Details => {
                self.selected = Some(e.id.clone());
                self.scroll_sel = true;
            }
            Act::Locked => {
                self.selected = Some(e.id.clone());
                self.scroll_sel = true;
                let why = if e.toggle_block.is_empty() { t("此项目不支持启用或禁用。", "This item can't be enabled or disabled.").to_string() } else { e.toggle_block.clone() };
                self.toast(ctx, tf!("无法更改“{}”。{}", "Can't change “{}”. {}", e.name, why), Tone::Yellow, None);
            }
            Act::Copy => {
                ctx.copy_text(e.raw_command.clone());
                self.toast(ctx, t("命令已复制", "Command copied"), Tone::Green, None);
            }
            Act::Open => open_location(&e),
            Act::Goto => {
                self.focus_item = self.managed.items.iter().find(|i| i.entry_id().as_ref() == Some(&e.id)).map(|i| i.id.clone());
                self.tab = Tab::Managed;
            }
            Act::Take => self.take = Some(TakeDialog { entry: e, group: Group::Medium, delay: 0, deps: vec![], with_task: true }),
            Act::ClearFilters | Act::ShowServices => {}
        }
    }

    fn take_window(&mut self, ctx: &egui::Context) {
        let busy = self.busy();
        let (need_task, others) = (self.task_known && !self.task_installed, self.managed.items.iter().filter(|i| !i.pending).map(|i| (i.id.clone(), i.name.clone(), i.ready_when.is_empty())).collect::<Vec<_>>());
        let Some(d) = self.take.as_mut() else { return };
        // Enter confirms, unless it is being used inside a field.
        let mut go = !busy && ctx.memory(|m| m.focused()).is_none() && !egui::Popup::is_any_open(ctx) && ctx.input(|i| i.key_pressed(egui::Key::Enter));
        let mut cancel = false;
        let resp = dialog("take", ctx, 480.0, |ui| {
            ui.label(sbt(tf!("将“{}”添加到启动计划？", "Add “{}” to the startup plan?", d.entry.name), 17.0, TEXT()));
            ui.add_space(6.0);
            let task = d.entry.kind == SourceKind::Task;
            let say = if task {
                t("此应用由计划任务启动。LogonLoom 不会更改该任务，应用的权限也保持不变：Windows 仍会在你登录时启动它；如果没有启动，LogonLoom 会运行该任务。其他应用可以等它启动后再启动。", "A scheduled task starts this app. LogonLoom leaves the task and the app's rights as they are: Windows still starts it when you sign in, and LogonLoom runs the task if that doesn't happen. Other apps can wait for it.")
            } else if d.entry.needs_admin {
                t("LogonLoom 将在你登录时启动此应用，并为所有用户禁用其原有的 Windows 启动项。其他用户登录时，此应用将不再启动。你可以随时还原。", "LogonLoom starts this app when you sign in and disables its original Windows startup entry for all users. It no longer starts when other users sign in. You can restore it at any time.")
            } else {
                t("LogonLoom 将在你登录时启动此应用，并禁用其原有的 Windows 启动项。你可以随时还原。", "LogonLoom starts this app when you sign in and disables its original Windows startup entry. You can restore it at any time.")
            };
            ui.add(egui::Label::new(txt(say, 12.0, TEXT2())).wrap());
            ui.add_space(14.0);
            form_row(ui, 92.0, t("优先级", "Priority"), |ui| {
                group_picker(ui, &mut d.group);
            });
            // Windows decides when a task runs, so a delay or a dependency would promise too much.
            if !task {
                form_row(ui, 92.0, t("登录后延迟", "Delay after sign-in"), |ui| {
                    number(ui, egui::DragValue::new(&mut d.delay).range(0..=3600).suffix(t(" 秒", " s")));
                    ui.label(txt(t("从登录时开始计算", "Counted from sign-in"), 12.0, TEXT3()));
                });
            }
            if !others.is_empty() && !task {
                form_row(ui, 92.0, t("依赖应用", "Depends on"), |ui| dep_picker(ui, &others, &mut d.deps));
                dep_note(ui, 92.0, &others, &d.deps);
            }
            if need_task {
                ui.add_space(4.0);
                if check(ui, t("登录时启动 LogonLoom（必需）", "Start LogonLoom when I sign in (required)"), d.with_task).clicked() {
                    d.with_task = !d.with_task;
                }
            }
            ui.add_space(18.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_enabled_ui(!busy && (!need_task || d.with_task), |ui| {
                    if (if d.entry.needs_admin && !task { shield_button(ui, t("添加", "Add"), true) } else { primary_button(ui, t("添加", "Add")) }).clicked() {
                        go = true;
                    }
                });
                if button(ui, t("取消", "Cancel")).clicked() {
                    cancel = true;
                }
            });
        });
        if go && (!need_task || d.with_task) {
            let d = self.take.take().unwrap();
            self.change(ctx, t("正在添加到启动计划…", "Adding to the startup plan…"), move || {
                if need_task {
                    takeover::install_self_task()?;
                }
                takeover::take(&d.entry, d.group, d.delay, &|it| {
                    it.depends_on = d.deps.clone();
                    Ok(())
                })
                .map(|it| tf!("已将“{}”添加到启动计划。下次登录时生效。", "“{}” added to the startup plan. Takes effect at next sign-in.", it.name))
                .map_err(|e| tf!("无法添加到启动计划。{}", "Couldn't add to the startup plan. {}", e))
            });
        } else if cancel || resp.should_close() {
            self.take = None;
        }
    }
}

/// Is there a file to show in Explorer?
fn can_open(e: &StartupEntry) -> bool {
    e.kind == SourceKind::StartupFolder || e.file == FileState::Present
}

/// Everything that can be done with an entry: the same list behind ⋯, a right click and in the details.
/// Worth saying why not? (Nobody looks for a part of Windows in the plan.)
fn cannot_add(e: &StartupEntry) -> bool {
    !e.managed && !e.can_take_over && !e.take_block.is_empty() && e.tier != Tier::Windows
}

fn entry_menu(ui: &mut egui::Ui, e: &StartupEntry, mine: bool, on: bool) -> Option<Act> {
    let mut out = None;
    ui.set_min_width(190.0);
    let mut item = |ui: &mut egui::Ui, enabled: bool, text: &str, a: Act| {
        if ui.add_enabled(enabled, egui::Button::new(text).frame_when_inactive(false)).clicked() {
            out = Some(a);
            ui.close();
        }
    };
    if e.managed {
        item(ui, true, t("在启动计划中查看", "View in startup plan"), Act::Goto);
        // Off, its task cannot be run by the plan either.
        if e.kind == SourceKind::Task && e.can_toggle && !on {
            item(ui, true, t("启用", "Enable"), Act::Switch(true));
        }
    } else if e.can_toggle {
        item(ui, true, if on { t("禁用", "Disable") } else { t("启用", "Enable") }, Act::Switch(!on));
    }
    if e.can_take_over && !e.managed {
        item(ui, true, t("添加到启动计划…", "Add to startup plan…"), Act::Take);
    } else if cannot_add(e) {
        ui.add_enabled(false, egui::Button::new(t("添加到启动计划…", "Add to startup plan…")).frame_when_inactive(false)).on_disabled_hover_text(&e.take_block);
    }
    if e.managed || e.can_toggle || e.can_take_over || cannot_add(e) {
        ui.separator();
    }
    item(ui, can_open(e), t("打开文件所在的位置", "Open file location"), Act::Open);
    item(ui, true, t("复制命令", "Copy command"), Act::Copy);
    // Auto-classified "mine" entries (managed ones, LogonLoom itself) have nothing to toggle.
    if mine || e.tier != Tier::Mine {
        item(ui, true, if mine { t("从“我的应用”中移除", "Remove from My apps") } else { t("添加到“我的应用”", "Add to My apps") }, Act::Mine);
    }
    item(ui, true, t("详细信息", "Details"), Act::Details);
    out
}

// ---------------------------------------------------------------- pieces of the dialogs

fn dialog(id: &str, ctx: &egui::Context, width: f32, f: impl FnOnce(&mut egui::Ui)) -> egui::ModalResponse<()> {
    let frame = card().fill(POPUP()).corner_radius(12).inner_margin(Margin::same(24)).shadow(shadow(12, 32, 38, 130));
    let width = width.min(ctx.content_rect().width() - 80.0);
    egui::Modal::new(Id::new(id)).frame(frame).backdrop_color(Color32::from_black_alpha(if pal::is_dark() { 150 } else { 70 })).show(ctx, |ui| {
        ui.set_width(width);
        f(ui)
    })
}

/// Label on the left in a fixed column, controls on the right.
fn form_row(ui: &mut egui::Ui, label_w: f32, label: &str, f: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(vec2(label_w, 28.0), Layout::left_to_right(Align::Center), |ui| {
            ui.set_min_width(label_w);
            ui.label(txt(label, 13.0, TEXT2()));
        });
        f(ui);
    });
}

fn group_picker(ui: &mut egui::Ui, g: &mut Group) {
    let items: Vec<(String, Option<Color32>)> = Group::ALL.iter().map(|x| (group_title(*x).0.to_string(), None)).collect();
    if let Some(i) = segmented(ui, &items, Group::ALL.iter().position(|x| x == g).unwrap_or(1)) {
        *g = Group::ALL[i];
    }
}

/// `others`: (id, name, has no ready check).
fn dep_picker(ui: &mut egui::Ui, others: &[(String, String, bool)], deps: &mut Vec<String>) {
    let same = |d: &String, o: &(String, String, bool)| d == &o.0 || d.eq_ignore_ascii_case(&o.1);
    // Names that no longer exist stay visible, so they can be taken out.
    let gone: Vec<String> = deps.iter().filter(|d| !others.iter().any(|o| same(d, o))).cloned().collect();
    let missing = |g: &String| tf!("{}（不可用）", "{} (unavailable)", g);
    let mut names: Vec<String> = others.iter().filter(|o| deps.iter().any(|d| same(d, o))).map(|o| o.1.clone()).collect();
    names.extend(gone.iter().map(missing));
    let w = ui.available_width().min(300.0);
    let (mut cut, mut open) = (false, false);
    let paint = |ui: &mut egui::Ui| {
        let (rect, resp) = ui.allocate_exact_size(vec2(w, 28.0), Sense::click());
        open = egui::Popup::is_id_open(ui.ctx(), egui::Popup::default_response_id(&resp));
        let p = ui.painter();
        p.rect_filled(rect, 6, if resp.hovered() || open { BTN_HOVER() } else { RAISED() });
        if resp.has_focus() || open {
            p.rect_stroke(rect, 6, Stroke::new(1.5, ACCENT()), StrokeKind::Inside);
        } else if pal::is_dark() {
            p.rect_stroke(rect, 6, Stroke::new(1.0, if resp.hovered() { TEXT3() } else { BORDER_STRONG() }), StrokeKind::Inside);
        }
        let (text, col) = if names.is_empty() { (t("无", "None").to_string(), TEXT()) } else { (names.join(t("、", ", ")), TEXT()) };
        let mut job = egui::text::LayoutJob::simple_singleline(text, FontId::new(13.0, FontFamily::Proportional), col);
        job.wrap = egui::text::TextWrapping::truncate_at_width(w - 64.0);
        let g = p.layout_job(job);
        cut = g.elided;
        p.galley(egui::pos2(rect.left() + 10.0, rect.center().y - g.size().y / 2.0), g, col);
        if names.len() > 1 {
            p.text(rect.right_center() - vec2(28.0, 0.0), Align2::RIGHT_CENTER, names.len(), FontId::new(12.0, FontFamily::Proportional), TEXT3());
        }
        p.text(rect.right_center() - vec2(12.0, 0.0), Align2::RIGHT_CENTER, I_CHEV_D, FontId::new(9.0, icons()), TEXT2());
        resp
    };
    let mut resp = feel(ui, Feel::Chevron, paint).0.on_hover_cursor(egui::CursorIcon::PointingHand);
    if cut && !open {
        resp = resp.on_hover_text(names.join("\n"));
    }
    // Stays open while several are ticked; a click elsewhere or Esc closes it.
    egui::Popup::menu(&resp).width(w).close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside).show(|ui| {
        ui.set_min_width(w - 12.0);
        ui.spacing_mut().item_spacing.y = 2.0;
        egui::ScrollArea::vertical().max_height(240.0).show(ui, |ui| {
            for o in others {
                let has = deps.iter().any(|d| same(d, o));
                if pick_row(ui, &o.1, has).clicked() {
                    if has { deps.retain(|d| !same(d, o)) } else { deps.push(o.0.clone()) }
                }
            }
            for g in &gone {
                if pick_row(ui, &missing(g), true).clicked() {
                    deps.retain(|d| d != g);
                }
            }
        });
    });
}

/// The same arrow on every drop-down.
fn combo_arrow(ui: &egui::Ui, rect: Rect, _: &egui::style::WidgetVisuals, _: bool) {
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, I_CHEV_D, FontId::new(9.0, icons()), TEXT2());
}

/// A line of a list in which several things can be ticked.
fn pick_row(ui: &mut egui::Ui, text: &str, on: bool) -> egui::Response {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 30.0), Sense::click());
    let p = ui.painter();
    if resp.hovered() || resp.has_focus() {
        p.rect_filled(rect, 5, HOVER());
    }
    paint_box(p, Rect::from_center_size(egui::pos2(rect.left() + 16.0, rect.center().y), vec2(14.0, 14.0)), on, resp.hovered());
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), FontId::new(13.0, FontFamily::Proportional), TEXT());
    job.wrap = egui::text::TextWrapping::truncate_at_width(w - 42.0);
    let g = p.layout_job(job);
    p.galley(egui::pos2(rect.left() + 32.0, rect.center().y - g.size().y / 2.0), g, TEXT());
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Says what waiting for a program without a ready check really means.
fn dep_note(ui: &mut egui::Ui, indent: f32, others: &[(String, String, bool)], deps: &[String]) {
    let bare: Vec<&str> = others.iter().filter(|o| o.2 && deps.iter().any(|d| d == &o.0 || d.eq_ignore_ascii_case(&o.1))).map(|o| o.1.as_str()).collect();
    if !bare.is_empty() {
        ui.horizontal(|ui| {
            ui.add_space(indent + 8.0);
            ui.add(egui::Label::new(txt(tf!("“{}”未设置就绪条件，将在其进程启动后视为就绪。", "“{}” has no ready condition. It counts as ready once its process starts.", bare.join("、")), 12.0, WARNING())).wrap());
        });
    }
}

// ================================================================ orchestration

impl App {
    fn managed_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut add: Option<Group> = None;
        let mut launch = false;
        let mut changed = false;
        let launching = self.active.is_some();
        let managed = &mut self.managed;
        page_header(ui, t("启动计划", "Startup plan"), |ui| {
            ui.add_enabled_ui(!launching && !managed.items.is_empty(), |ui| {
                if primary_ico_button(ui, I_PLAY, t("立即启动", "Start now")).on_hover_text(t("启动计划中的所有应用。正在运行的应用不会重启。", "Starts every app in the plan. Running apps aren't restarted.")).clicked() {
                    launch = true;
                }
            });
            if press(ui, egui::Button::new(ico_txt(I_ADD, t("添加", "Add"), 13.0, FontFamily::Proportional, TEXT()))).clicked() {
                add = Some(Group::Medium);
            }
            menu_button(ui, Feel::Chevron, opens(egui::text::LayoutJob::simple_singleline(t("启动选项", "Startup options").into(), FontId::new(13.0, FontFamily::Proportional), TEXT2())), |ui| {
                ui.set_min_width(250.0);
                // Written once the value is settled, not on every step of a drag.
                let settled = |r: &egui::Response| r.drag_stopped() || r.lost_focus() || (r.changed() && !r.dragged() && !r.has_focus());
                egui::Grid::new("pol").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
                    ui.label(txt(t("同时启动的应用数上限", "Maximum apps starting at a time"), 13.0, TEXT2()));
                    changed |= settled(&number(ui, egui::DragValue::new(&mut managed.max_concurrency).range(1..=16).suffix(t(" 个", ""))));
                    ui.end_row();
                    ui.label(txt(t("“延迟”优先级的启动延迟", "Delay for Delayed priority"), 13.0, TEXT2()));
                    let mut dl = *managed.group_delays.get(&Group::Delayed).unwrap_or(&30);
                    let r = number(ui, egui::DragValue::new(&mut dl).range(0..=600).suffix(t(" 秒", " s")));
                    if r.changed() {
                        managed.group_delays.insert(Group::Delayed, dl);
                    }
                    changed |= settled(&r);
                    ui.end_row();
                });
            });
        });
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
        if launch {
            self.launch(ctx, vec![]);
        }
        for e in self.managed.validate() {
            ui.colored_label(DANGER(), e);
        }

        let last = self.latest();
        let mut act: Option<(String, MAct)> = None;
        let focus = self.focus_item.take();
        let now = ctx.input(|i| i.time);
        if let Some(f) = &focus {
            self.flash = Some((f.clone(), now + 1.4));
        }
        self.flash = self.flash.take().filter(|f| f.1 > now);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            for g in Group::ALL {
                let mut items: Vec<&ManagedItem> = self.managed.items.iter().filter(|i| i.group == g).collect();
                items.sort_by_key(|i| (i.order, &i.id));
                let (title, desc) = group_title(g);
                let gd = self.managed.group_delays.get(&g).copied().unwrap_or(0);
                let sub = if gd > 0 { tf!("登录 {} 秒后启动", "Starts {} s after sign-in", gd) } else { desc.to_string() };
                if items.is_empty() {
                    // One light line, no empty box. Hover offers to add here.
                    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::hover());
                    let hov = ui.rect_contains_pointer(r);
                    if hov {
                        ui.painter().rect_filled(r, 6, HOVER());
                    }
                    let gt = ui.painter().text(r.left_center() + vec2(4.0, 0.0), Align2::LEFT_CENTER, title, FontId::new(12.0, semibold()), TEXT2());
                    let what = if sub.is_empty() { t("无应用", "No apps").to_string() } else { format!("{} · {sub}", t("无应用", "No apps")) };
                    ui.painter().text(egui::pos2(gt.right().max(r.left() + 36.0) + 10.0, r.center().y), Align2::LEFT_CENTER, what, FontId::new(12.0, FontFamily::Proportional), TEXT3());
                    let b = Rect::from_min_max(egui::pos2(r.right() - 76.0, r.top() + 2.0), r.right_bottom() - vec2(4.0, 2.0));
                    let job = ico_txt(I_ADD, t("添加", "Add"), 12.0, FontFamily::Proportional, if hov { ACCENT() } else { TEXT3() });
                    if feel(ui, Feel::Button, |ui| ui.put(b, egui::Button::new(job).frame_when_inactive(false))).0.clicked() {
                        add = Some(g);
                    }
                    ui.add_space(6.0);
                    continue;
                }
                section_title(ui, title, &sub);
                let n = items.len();
                card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for (k, it) in items.iter().enumerate() {
                        if k > 0 {
                            let r = ui.available_rect_before_wrap();
                            ui.painter().hline(egui::Rangef::new(r.left() + 64.0, r.right()), r.top(), Stroke::new(1.0, BORDER()));
                        }
                        // The row itself senses clicks, underneath its buttons.
                        let shown = ui.scope_builder(UiBuilder::new().id_salt(&it.id).sense(Sense::click()), |ui| {
                            if ui.response().hovered() || ui.rect_contains_pointer(ui.response().rect) {
                                ui.painter().rect_filled(ui.response().rect.shrink(4.0), 6, HOVER());
                            }
                            Frame::new().inner_margin(Margin::symmetric(16, 12)).show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.spacing_mut().item_spacing.y = 4.0;
                                self.item_row(ui, it, (k, n), last.get(&it.id), &mut act);
                            });
                        })
                        .response;
                        shown.context_menu(|ui| {
                            if let Some(a) = item_menu(ui, it, (k, n)) {
                                act = Some((it.id.clone(), a));
                            }
                        });
                        if shown.double_clicked() {
                            act = Some((it.id.clone(), MAct::Edit));
                        }
                        if let Some((_, end)) = self.flash.as_ref().filter(|f| f.0 == it.id) {
                            ui.painter().rect_stroke(shown.rect.shrink(1.0), 9, Stroke::new(2.0, ACCENT().gamma_multiply(((end - now) / 1.4) as f32)), StrokeKind::Inside);
                            ui.ctx().request_repaint();
                        }
                        if focus.as_deref() == Some(it.id.as_str()) {
                            shown.scroll_to_me(Some(Align::Center));
                        }
                    }
                });
                ui.add_space(18.0);
            }
            if self.managed.items.is_empty() {
                ui.add_space(8.0);
                ui.add(egui::Label::new(txt(t("添加应用，以控制其在登录时的启动顺序和条件。", "Add apps to control the order and conditions in which they start when you sign in."), 13.0, TEXT3())).wrap());
            } else {
                ui.add_space(6.0);
                ui.add(egui::Label::new(txt(t("优先级决定启动的先后顺序。若要等待另一个应用就绪，请在“编辑”中设置“依赖应用”。", "Priority sets the order in which apps start. To wait until another app is ready, set Depends on in Edit."), 12.0, TEXT3())).wrap());
            }
        });
        if let Some(g) = add {
            self.open_picker(ctx, g);
        }
        if let Some((id, a)) = act {
            self.item_action(ctx, id, a, &last);
        }
    }

    fn item_row(&self, ui: &mut egui::Ui, it: &ManagedItem, at: (usize, usize), last: Option<&Last>, act: &mut Option<(String, MAct)>) {
        let mut hit = |a: MAct| *act = Some((it.id.clone(), a));
        ui.horizontal(|ui| {
            if switch(ui, it.enabled, true).on_hover_text(t("登录时启动此应用", "Start this app when you sign in")).clicked() {
                hit(MAct::Toggle);
            }
            ui.add_space(4.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                more_menu(ui, TEXT2(), |ui| {
                    if let Some(a) = item_menu(ui, it, at) {
                        hit(a);
                    }
                });
                if button(ui, t("编辑", "Edit")).clicked() {
                    hit(MAct::Edit);
                }
                ui.add_enabled_ui(it.enabled && !it.pending && self.active.is_none(), |ui| {
                    if icon_button(ui, I_PLAY, t("立即启动。如果应用正在运行，则仅检查其状态。", "Start now. If the app is running, only its status is checked.")).clicked() {
                        hit(MAct::Run);
                    }
                });
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.add(egui::Label::new(sbt(&it.name, 14.0, if it.enabled { TEXT() } else { TEXT3() })).truncate()).on_hover_text(&it.target.path);
                    if let Some(l) = last {
                        // How long it took, for the states where that says something.
                        let secs = if matches!(l.state, ItemState::Ready | ItemState::TimedOut) { format!(" · {}", fmt_secs(l.secs)) } else { String::new() };
                        if clickable_chip(ui, &tf!("上次：{}{}", "Last: {}{}", l.state.label(), secs), state_tone(l.state)).on_hover_text(t("在启动时间线中查看", "View in Timeline")).clicked() {
                            hit(MAct::Timeline);
                        }
                    }
                    match self.live.get(&it.id) {
                        Some(Some(true)) => {
                            status(ui, t("正在运行", "Running"), Tone::Green);
                        }
                        Some(Some(false)) => {
                            status(ui, t("未运行", "Not running"), Tone::Gray);
                        }
                        _ => {}
                    }
                });
            });
        });
        // One quiet line: what it waits for, what counts as ready, where it came from.
        let mut parts: Vec<(String, String, Color32)> = vec![];
        if it.delay_seconds > 0 {
            parts.push((tf!("登录 {} 秒后启动", "Starts {} s after sign-in", it.delay_seconds), String::new(), TEXT2()));
        }
        if !it.depends_on.is_empty() {
            let names: Vec<String> = it.depends_on.iter().map(|d| self.managed.resolve(d).map(|x| x.name.clone()).unwrap_or(d.clone())).collect();
            parts.push((tf!("在“{}”就绪后启动", "Starts after {} is ready", names.join("、")), String::new(), TEXT2()));
        }
        for c in &it.wait_for {
            parts.push((tf!("启动条件：{}", "Start condition: {}", cond_say(c)), c.to_string(), TEXT2()));
        }
        for c in &it.ready_when {
            parts.push((tf!("就绪条件：{}", "Ready when: {}", cond_say(c)), c.to_string(), TEXT2()));
        }
        if it.auto_reclaim {
            parts.push((t("保持禁用原启动项", "Keep original entry disabled").into(), t("如果应用重新启用其 Windows 启动项，则自动将其禁用。", "If the app turns its Windows startup entry back on, disable it automatically.").into(), TEXT3()));
        }
        parts.push(match &it.origin {
            Some(o) => (tf!("来源：{}", "Source: {}", o.source), String::new(), TEXT3()),
            None if it.target.kind == TargetKind::Task => (t("来源：计划任务", "Source: Scheduled task").into(), t("由 Windows 在登录时启动。如果没有启动，LogonLoom 会运行该任务。", "Windows starts it at sign-in. If that doesn't happen, LogonLoom runs the task.").into(), TEXT3()),
            None => (t("来源：手动添加", "Source: Manual").into(), String::new(), TEXT3()),
        });
        if let Some(summary) = limits_row_summary(&it.limits, self.topo()) {
            let tip = limits_row_tooltip(&it.limits, self.topo(), self.live_limits.get(&it.id));
            parts.push((summary, tip, TEXT2()));
        }
        if !it.notes.trim().is_empty() {
            parts.push((it.notes.trim().to_string(), String::new(), TEXT3()));
        }
        Frame::new().inner_margin(Margin { left: 56, ..Margin::ZERO }).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 2.0);
                for (i, (s, tip, col)) in parts.iter().enumerate() {
                    if i > 0 {
                        ui.label(txt("·", 12.0, TEXT3()));
                    }
                    let r = ui.label(txt(s, 12.0, *col));
                    if !tip.is_empty() {
                        r.on_hover_text(tip);
                    }
                }
            });
        });
    }

    fn item_action(&mut self, ctx: &egui::Context, id: String, a: MAct, last: &HashMap<String, Last>) {
        match a {
            MAct::Edit => self.open_editor(&id),
            MAct::Run => self.launch(ctx, vec![id]),
            MAct::Timeline => {
                self.tab = Tab::Timeline;
                self.run_sel = last.get(&id).map(|l| l.run.clone());
                self.tl_sel = Some(id);
            }
            MAct::Toggle => {
                // Set to what the user saw flipped, not a blind toggle of whatever is on disk now.
                let prev_it = self.managed.items.iter().find(|i| i.id == id).cloned();
                let want = !prev_it.as_ref().map(|i| i.enabled).unwrap_or(true);
                let live_topo = limits::topology();
                let had_effective = prev_it
                    .as_ref()
                    .is_some_and(|i| i.enabled && !i.pending && i.limits.resolve(live_topo).is_some());
                let had_limits = prev_it
                    .as_ref()
                    .is_some_and(|i| i.limits.resolve(live_topo).is_some());
                self.mutate(ctx, |c| {
                    let i = c.items.iter_mut().find(|i| i.id == id).ok_or(t("此项目已不存在。", "This item no longer exists."))?;
                    if i.pending {
                        return Err(t("正在处理此项目，请稍后重试。", "This item is being processed. Try again later.").into());
                    }
                    i.enabled = want;
                    Ok(())
                });
                if had_limits && self.acts() {
                    limits::notify_tray_limits_changed();
                    self.live_for = None;
                    let now_disabled = self.managed.items.iter().find(|i| i.id == id).is_some_and(|i| !i.enabled);
                    if had_effective
                        && !want
                        && now_disabled
                        && !crate::elevate::raised()
                        && crate::tray::find_tray().is_none()
                    {
                        if let Some(prev_item) = prev_it {
                            let saved_cfg = self.managed.clone();
                            let item_id = id.clone();
                            let name = prev_item.name.clone();
                            self.work(
                                ctx,
                                t("正在恢复进程默认设置…", "Restoring default process settings…").into(),
                                false,
                                move || execute_save_limit_action(SaveLimitAction::Restore, true, &item_id, &prev_item, &saved_cfg),
                                move |a, ctx, (_applied, denied, restored)| {
                                    a.live_for = None;
                                    if let Some((msg, tone)) = format_disable_restore_toast(&name, denied, restored) {
                                        a.toast(ctx, msg, tone, None);
                                    }
                                },
                            );
                        }
                    }
                }
            }
            MAct::Group(g) => self.mutate(ctx, |c| {
                let order = c.next_order(g);
                let i = c.items.iter_mut().find(|i| i.id == id).ok_or(t("此项目已不存在。", "This item no longer exists."))?;
                if i.pending {
                    return Err(t("正在处理此项目，请稍后重试。", "This item is being processed. Try again later.").into());
                }
                if i.group != g {
                    (i.group, i.order) = (g, order);
                }
                Ok(())
            }),
            MAct::Up | MAct::Down => {
                let dir = if a == MAct::Up { -1 } else { 1 };
                self.mutate(ctx, |c| {
                    let g = c.items.iter().find(|i| i.id == id).map(|i| i.group).ok_or(t("此项目已不存在。", "This item no longer exists."))?;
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
            MAct::Release => {
                let Some(it) = self.managed.items.iter().find(|i| i.id == id) else { return };
                self.confirm = Some(if it.origin.is_some() {
                    Confirm {
                        title: tf!("还原“{}”的 Windows 启动项？", "Restore the Windows startup entry for “{}”?", it.name),
                        body: t("此应用将从启动计划中移除，并恢复为由 Windows 启动。正在运行的应用不受影响。", "The app is removed from the startup plan and Windows starts it again. A running app isn't affected.").into(),
                        button: t("还原", "Restore").into(),
                        admin: it.origin.as_ref().is_some_and(|o| o.original.approved.as_ref().is_some_and(|a| a.machine)),
                        item_id: id,
                        service: None,
                    }
                } else {
                    Confirm {
                        title: tf!("从启动计划中删除“{}”？", "Delete “{}” from the startup plan?", it.name),
                        body: if it.target.kind == TargetKind::Task { t("计划任务不受影响，Windows 仍会通过它启动此应用。", "The scheduled task isn't affected. Windows still starts the app with it.") } else { t("Windows 启动设置和正在运行的应用不受影响。", "Windows startup settings and running apps aren't affected.") }.into(),
                        button: t("删除", "Delete").into(),
                        item_id: id,
                        service: None,
                        admin: false,
                    }
                });
            }
        }
    }

    fn open_editor(&mut self, id: &str) {
        if let Some(it) = self.managed.items.iter().find(|i| i.id == id).cloned() {
            let deps = it.depends_on.iter().map(|d| self.managed.resolve(d).map(|x| x.id.clone()).unwrap_or(d.clone())).collect();
            let topo = self.topo().clone();
            self.detect = None;
            self.editor = Some(Editor::new(it, deps, false, &topo));
        }
    }

    fn run_play_action(&mut self, ctx: &egui::Context, act: &[String]) {
        match act.first().map(String::as_str) {
            Some("edit") => {
                if let Some(id) = act.get(1) {
                    self.open_editor(id);
                }
            }
            Some("preset") => {
                if let (Some(ed), Some(p)) = (self.editor.as_mut(), act.get(1).map(String::as_str)) {
                    ed.item.limits.preset = match p {
                        "none" => LimitPreset::None,
                        "bg" => LimitPreset::BackgroundSaver,
                        "custom" => LimitPreset::Custom,
                        _ => ed.item.limits.preset,
                    };
                }
            }
            Some("affinity") => {
                let topo = self.topo().clone();
                if let (Some(ed), Some(spec)) = (self.editor.as_mut(), act.get(1).map(String::as_str)) {
                    match spec {
                        "all" => ed.item.limits.affinity = CpuAffinity::All,
                        "e" => ed.item.limits.affinity = CpuAffinity::EfficiencyCores,
                        "single" => ed.item.limits.affinity = CpuAffinity::SingleCore,
                        s if s.starts_with("mask:") => {
                            let hex = s.trim_start_matches("mask:").trim_start_matches("0x");
                            if let Ok(m) = u64::from_str_radix(hex, 16) {
                                let eff = m & topo.system_mask;
                                let mask = if eff != 0 { eff } else { ed.custom_mask };
                                ed.custom_mask = mask;
                                ed.item.limits.affinity = CpuAffinity::Mask(mask);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Some("prio") => {
                if let (Some(ed), Some(p)) = (self.editor.as_mut(), act.get(1).map(String::as_str)) {
                    ed.item.limits.priority = match p {
                        "idle" => CpuPriority::Idle,
                        "below" => CpuPriority::BelowNormal,
                        "normal" => CpuPriority::Normal,
                        "above" => CpuPriority::AboveNormal,
                        "high" => CpuPriority::High,
                        _ => CpuPriority::Default,
                    };
                }
            }
            Some("eco") => {
                if let (Some(ed), Some(v)) = (self.editor.as_mut(), act.get(1).map(String::as_str)) {
                    ed.item.limits.efficiency_mode = v == "1" || v == "true";
                }
            }
            Some("io") => {
                if let (Some(ed), Some(v)) = (self.editor.as_mut(), act.get(1).map(String::as_str)) {
                    ed.item.limits.io_priority = match v {
                        "low" => IoPriority::Low,
                        "very_low" => IoPriority::VeryLow,
                        _ => IoPriority::Default,
                    };
                }
            }
            Some("scroll_end") => {
                if let Some(ed) = self.editor.as_mut() {
                    ed.scroll_bottom_frames = 3;
                }
            }
            Some("detect") => {
                self.open_detect_dialog(ctx);
            }
            _ => {}
        }
    }

    fn confirm_window(&mut self, ctx: &egui::Context) {
        let busy = self.busy();
        let Some(c) = self.confirm.as_ref() else { return };
        let mut go = false;
        let mut cancel = false;
        // Enter does nothing here on purpose.
        let resp = dialog("confirm", ctx, 420.0, |ui| {
            ui.label(sbt(&c.title, 17.0, TEXT()));
            ui.add_space(6.0);
            ui.add(egui::Label::new(txt(&c.body, 13.0, TEXT2())).wrap());
            ui.add_space(18.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let r = if c.admin { shield_button(ui, &c.button, true) } else { danger_button(ui, &c.button) };
                if r.clicked() && !busy {
                    go = true;
                }
                if button(ui, t("取消", "Cancel")).clicked() {
                    cancel = true;
                }
            });
        });
        if go {
            let c = self.confirm.take().unwrap();
            if let Some(e) = c.service {
                self.write_switch(ctx, *e, false);
                return;
            }
            let prev_it = self.managed.items.iter().find(|i| i.id == c.item_id).cloned();
            let live_topo = limits::topology();
            let had_effective = prev_it
                .as_ref()
                .is_some_and(|i| i.enabled && !i.pending && i.limits.resolve(live_topo).is_some());
            self.change(ctx, t("正在还原…", "Restoring…"), move || {
                let r = takeover::release(&c.item_id);
                if r.is_ok() {
                    limits::notify_tray_limits_changed();
                    if had_effective && !crate::elevate::raised() && crate::tray::find_tray().is_none() {
                        if let Some(prev_item) = prev_it {
                            let saved_cfg = ManagedConfig::load();
                            let _ = execute_save_limit_action(SaveLimitAction::Restore, true, &c.item_id, &prev_item, &saved_cfg);
                        }
                    }
                }
                r
            });
        } else if cancel || resp.should_close() {
            self.confirm = None;
        }
    }

    fn editor_window(&mut self, ctx: &egui::Context) {
        let detect_open = self.detect.is_some();
        let topo = self.topo().clone();
        let Some(ed) = self.editor.as_mut() else { return };
        let others: Vec<(String, String, bool)> = self.managed.items.iter().filter(|i| i.id != ed.item.id).map(|i| (i.id.clone(), i.name.clone(), i.ready_when.is_empty())).collect();
        let mut save = !detect_open && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::S) || i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter));
        let mut cancel = false;
        let mut open_detect = false;
        let resp = dialog("editor", ctx, 660.0, |ui| {
            ui.label(sbt(if ed.is_new { t("手动添加应用", "Add app manually").to_string() } else { tf!("编辑“{}”", "Edit “{}”", ed.orig.name) }, 17.0, TEXT()));
            ui.add_space(12.0);
            let content_x = ui.available_rect_before_wrap().x_range();
            let form = dialog_scroll_area(ui, "editor_scroll", (ctx.content_rect().height() - 204.0).max(200.0), |ui| {
                ui.add_space(4.0);
                let lw: f32 = if core::english() { 114.0 } else { 104.0 };
                        let row = |ui: &mut egui::Ui, label: &str, f: &mut dyn FnMut(&mut egui::Ui)| form_row(ui, lw, label, |ui| f(ui));
                        let line = |ui: &mut egui::Ui| {
                            ui.add_space(5.0);
                            let r = ui.available_rect_before_wrap();
                            ui.painter().hline(r.x_range(), r.top(), Stroke::new(1.0, BORDER()));
                            ui.add_space(6.0);
                        };
                        let wide = f32::INFINITY;
                        row(ui, t("名称", "Name"), &mut |ui| {
                            field(ui, egui::TextEdit::singleline(&mut ed.item.name).margin(FIELD_IN).desired_width(wide));
                        });
                        row(ui, t("类型", "Type"), &mut |ui| {
                            let it = &mut ed.item;
                            let kind_label = |k: TargetKind| match k {
                                TargetKind::Exe => t("应用 (.exe)", "App (.exe)"),
                                TargetKind::Shortcut => t("快捷方式或 Microsoft Store 应用", "Shortcut or Microsoft Store app"),
                                TargetKind::Script => t("脚本 (.ps1、.cmd、.vbs)", "Script (.ps1, .cmd, .vbs)"),
                                TargetKind::Task => t("计划任务（用于需要管理员权限的应用）", "Scheduled task (for apps that need administrator rights)"),
                            };
                            combo_chrome(ui, |ui| {
                                feel(ui, Feel::Chevron, |ui| egui::ComboBox::from_id_salt("kind").icon(combo_arrow).width(300.0).selected_text(kind_label(it.target.kind)).show_ui(ui, |ui| {
                                    for k in [TargetKind::Exe, TargetKind::Shortcut, TargetKind::Script, TargetKind::Task] {
                                        ui.selectable_value(&mut it.target.kind, k, kind_label(k));
                                    }
                                }).response)
                            });
                        });
                let is_task = ed.item.target.kind == TargetKind::Task;
                row(ui, if is_task { t("任务路径", "Task path") } else { t("路径", "Path") }, &mut |ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if !is_task && button(ui, t("浏览…", "Browse…")).clicked() && let Some(a) = pick_file(t("选择应用", "Choose an app")).and_then(|f| apps::from_file(&f)) {
                            if ed.item.name.trim().is_empty() {
                                ed.item.name = a.name;
                            }
                            ed.item.target = a.target;
                        }
                        field(ui, egui::TextEdit::singleline(&mut ed.item.target.path).margin(FIELD_IN).desired_width(wide).font(egui::TextStyle::Monospace));
                    });
                });
                if !is_task {
                    row(ui, t("参数", "Arguments"), &mut |ui| {
                        field(ui, egui::TextEdit::singleline(&mut ed.item.target.args).hint_text(t("可选", "Optional")).margin(FIELD_IN).desired_width(wide).font(egui::TextStyle::Monospace));
                    });
                    row(ui, t("起始位置", "Start in"), &mut |ui| {
                        field(ui, egui::TextEdit::singleline(&mut ed.item.target.work_dir).hint_text(t("应用所在的文件夹", "The app's folder")).margin(FIELD_IN).desired_width(wide).font(egui::TextStyle::Monospace));
                    });
                }
                if ed.item.target.kind == TargetKind::Script {
                    row(ui, "PowerShell", &mut |ui| {
                        ui.spacing_mut().item_spacing.x = 18.0;
                        let x = &mut ed.item.target;
                        x.ps_bypass ^= check(ui, "-ExecutionPolicy Bypass", x.ps_bypass).clicked();
                        x.use_pwsh ^= check(ui, t("使用 PowerShell 7", "Use PowerShell 7"), x.use_pwsh).clicked();
                    });
                }
                line(ui);
                row(ui, t("优先级", "Priority"), &mut |ui| group_picker(ui, &mut ed.item.group));
                row(ui, t("登录后延迟", "Delay after sign-in"), &mut |ui| {
                    number(ui, egui::DragValue::new(&mut ed.item.delay_seconds).range(0..=3600).suffix(t(" 秒", " s")));
                    ui.label(txt(t("从登录时开始计算", "Counted from sign-in"), 12.0, TEXT3()));
                });
                row(ui, t("依赖应用", "Depends on"), &mut |ui| {
                    if others.is_empty() && ed.deps.is_empty() {
                        ui.label(txt(t("没有其他应用", "No other apps"), 12.0, TEXT3()));
                    } else {
                        dep_picker(ui, &others, &mut ed.deps);
                    }
                });
                dep_note(ui, lw, &others, &ed.deps);
                row(ui, t("启动条件", "Start condition"), &mut |ui| cond_field(ui, &mut ed.wait_for));
                line(ui);
                row(ui, t("就绪条件", "Ready condition"), &mut |ui| cond_field(ui, &mut ed.ready_when));
                row(ui, t("超时", "Time-out"), &mut |ui| {
                    number(ui, egui::DragValue::new(&mut ed.item.timeout_seconds).range(1..=3600).suffix(t(" 秒", " s")));
                    ui.label(txt(t("启动条件和就绪条件分别计时", "Applies to each condition separately"), 12.0, TEXT3()));
                });
                line(ui);
                row(ui, t("进程名称", "Process name"), &mut |ui| {
                    field(ui, egui::TextEdit::singleline(&mut ed.item.running_match).margin(FIELD_IN).desired_width(wide).hint_text(t("可选。默认按应用路径识别；脚本需填写进程名称", "Optional. Apps are recognized by path; scripts need a process name")));
                });
                // Not for an entry of all users: switching that off again would need a prompt every time.
                if ed.item.origin.as_ref().is_some_and(|o| !o.original.approved.as_ref().is_some_and(|a| a.machine)) {
                    row(ui, t("保持禁用原启动项", "Keep original entry disabled"), &mut |ui| {
                        ed.item.auto_reclaim ^= check(ui, t("如果应用重新启用其 Windows 启动项，则自动将其禁用", "If the app turns its Windows startup entry back on, disable it automatically"), ed.item.auto_reclaim).clicked();
                    });
                }

                // ---- Resource limits (progressive disclosure right before Notes)
                line(ui);
                row(ui, t("资源限制", "Resource limits"), &mut |ui| {
                    let presets = [LimitPreset::None, LimitPreset::BackgroundSaver, LimitPreset::Custom];
                    let items: Vec<(String, Option<Color32>)> = presets.iter().map(|p| (p.label().to_string(), None)).collect();
                    let cur = presets.iter().position(|p| *p == ed.item.limits.preset).unwrap_or(0);
                    if let Some(i) = segmented(ui, &items, cur) {
                        ed.item.limits.preset = presets[i];
                    }
                });

                if ed.item.limits.preset == LimitPreset::BackgroundSaver {
                    ui.horizontal(|ui| {
                        ui.add_space(lw + 8.0);
                        ui.add(egui::Label::new(txt(bg_saver_summary(&topo), 12.0, TEXT3())).wrap());
                    });
                } else if ed.item.limits.preset == LimitPreset::Custom {
                    row(ui, t("进程优先级", "Process priority"), &mut |ui| {
                        let prios = [
                            CpuPriority::Default,
                            CpuPriority::Idle,
                            CpuPriority::BelowNormal,
                            CpuPriority::Normal,
                            CpuPriority::AboveNormal,
                            CpuPriority::High,
                        ];
                        combo_chrome(ui, |ui| {
                            feel(ui, Feel::Chevron, |ui| {
                                egui::ComboBox::from_id_salt("lim_prio")
                                    .icon(combo_arrow)
                                    .width(200.0)
                                    .selected_text(ed.item.limits.priority.label())
                                    .show_ui(ui, |ui| {
                                        for p in prios {
                                            ui.selectable_value(&mut ed.item.limits.priority, p, p.label());
                                        }
                                    })
                                    .response
                            })
                        });
                    });
                    let eco_conflict = ed.item.limits.priority.is_above_normal();
                    row(ui, t("效率模式", "Efficiency mode"), &mut |ui| {
                        let shown_on = !eco_conflict && ed.item.limits.efficiency_mode;
                        let r = check_enabled(
                            ui,
                            t("启用 Windows 效率模式（EcoQoS）", "Enable Windows Efficiency mode (EcoQoS)"),
                            shown_on,
                            !eco_conflict,
                        );
                        if !eco_conflict && r.clicked() {
                            ed.item.limits.efficiency_mode = !ed.item.limits.efficiency_mode;
                        }
                    });
                    if eco_conflict {
                        ui.horizontal(|ui| {
                            ui.add_space(lw + 8.0);
                            ui.add(egui::Label::new(txt(t("高于正常或高进程优先级下不可用", "Unavailable with Above normal or High process priority"), 12.0, TEXT3())).wrap());
                        });
                    }
                    row(ui, t("磁盘 I/O", "Disk I/O"), &mut |ui| {
                        let ios = [IoPriority::Default, IoPriority::Low, IoPriority::VeryLow];
                        combo_chrome(ui, |ui| {
                            feel(ui, Feel::Chevron, |ui| {
                                egui::ComboBox::from_id_salt("lim_io")
                                    .icon(combo_arrow)
                                    .width(200.0)
                                    .selected_text(ed.item.limits.io_priority.label())
                                    .show_ui(ui, |ui| {
                                        for io in ios {
                                            ui.selectable_value(&mut ed.item.limits.io_priority, io, io.label());
                                        }
                                    })
                                    .response
                            })
                        });
                    });
                    row(ui, t("CPU 核心", "CPU cores"), &mut |ui| {
                        let cur_mode = ed.item.limits.affinity.mode_code();
                        let selected_text = affinity_dropdown_label(&ed.item.limits.affinity, &topo);
                        let mut next_mode = cur_mode;
                        combo_chrome(ui, |ui| {
                            feel(ui, Feel::Chevron, |ui| {
                                egui::ComboBox::from_id_salt("lim_aff")
                                    .icon(combo_arrow)
                                    .width(200.0)
                                    .selected_text(selected_text)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut next_mode, 0, affinity_dropdown_label(&CpuAffinity::All, &topo));
                                        ui.selectable_value(&mut next_mode, 1, affinity_dropdown_label(&CpuAffinity::EfficiencyCores, &topo));
                                        ui.selectable_value(&mut next_mode, 2, affinity_dropdown_label(&CpuAffinity::SingleCore, &topo));
                                        ui.selectable_value(&mut next_mode, 3, affinity_dropdown_label(&CpuAffinity::Mask(1), &topo));
                                    })
                                    .response
                            })
                        });
                        if next_mode != cur_mode {
                            ed.item.limits.affinity = match next_mode {
                                0 => CpuAffinity::All,
                                1 => CpuAffinity::EfficiencyCores,
                                2 => CpuAffinity::SingleCore,
                                _ => {
                                    let m = ed.custom_mask & topo.system_mask;
                                    let safe = if m != 0 {
                                        m
                                    } else if topo.single_core_mask != 0 {
                                        topo.single_core_mask
                                    } else {
                                        limits::highest_bit(topo.system_mask).max(1)
                                    };
                                    ed.custom_mask = safe;
                                    CpuAffinity::Mask(safe)
                                }
                            };
                        }
                        if matches!(ed.item.limits.affinity, CpuAffinity::EfficiencyCores | CpuAffinity::SingleCore) {
                            if let Some(m) = limits::resolve_affinity(&ed.item.limits.affinity, &topo) {
                                ui.label(txt(CpuTopology::format_mask_cpus(m), 12.0, TEXT3()));
                            }
                        }
                    });
                    if let CpuAffinity::Mask(ref mut m) = ed.item.limits.affinity {
                        if (*m & topo.system_mask) == 0 && topo.system_mask != 0 {
                            *m = if (ed.custom_mask & topo.system_mask) != 0 {
                                ed.custom_mask & topo.system_mask
                            } else {
                                topo.single_core_mask.max(1) & topo.system_mask
                            };
                            ed.custom_mask = *m;
                        }
                        ui.horizontal(|ui| {
                            ui.add_space(lw + 8.0);
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 4.0;
                                let bits: Vec<u8> = (0..64u8).filter(|&b| (topo.system_mask & (1u64 << b)) != 0).collect();
                                let cols = 8usize;
                                let gap = 4.0f32;
                                let cell_w = ((ui.available_width() - (cols as f32 - 1.0) * gap) / cols as f32).clamp(38.0, 50.0);
                                for chunk in bits.chunks(cols) {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = gap;
                                        for &b in chunk {
                                            let bit_m = 1u64 << b;
                                            let on = (*m & bit_m) != 0;
                                            let is_last = (*m & topo.system_mask) == bit_m;
                                            let (rect, resp) = ui.allocate_exact_size(vec2(cell_w, 26.0), Sense::click());
                                            let p = ui.painter();
                                            if on {
                                                let bg = if resp.hovered() && !is_last { Tone::Info.colors().1 } else { SELECTED() };
                                                p.rect_filled(rect, 5, bg);
                                                p.rect_stroke(rect, 5, Stroke::new(1.0, ACCENT()), StrokeKind::Inside);
                                            } else {
                                                p.rect_filled(rect, 5, if resp.hovered() { HOVER() } else { FIELD() });
                                                p.rect_stroke(rect, 5, Stroke::new(1.0, if resp.hovered() { TEXT2() } else { OUTLINE() }), StrokeKind::Inside);
                                            }
                                            if resp.has_focus() {
                                                p.rect_stroke(rect.expand(1.0), 6, Stroke::new(1.5, ACCENT()), StrokeKind::Inside);
                                            }
                                            let mut job = egui::text::LayoutJob::default();
                                            let num_col = if on { TEXT() } else { TEXT3() };
                                            job.append(
                                                &b.to_string(),
                                                0.0,
                                                egui::TextFormat {
                                                    font_id: FontId::new(12.0, if on { semibold() } else { FontFamily::Proportional }),
                                                    color: num_col,
                                                    valign: Align::Center,
                                                    ..Default::default()
                                                },
                                            );
                                            if let Some(is_e) = topo.logical_cpu_is_e_core(b) {
                                                job.append(
                                                    if is_e { "E" } else { "P" },
                                                    3.0,
                                                    egui::TextFormat {
                                                        font_id: FontId::new(10.0, FontFamily::Proportional),
                                                        color: if on && is_e { ACCENT() } else { TEXT3() },
                                                        valign: Align::Center,
                                                        ..Default::default()
                                                    },
                                                );
                                            }
                                            let g = p.layout_job(job);
                                            p.galley(rect.center() - g.size() / 2.0, g, num_col);
                                            let tip = if is_last {
                                                t("至少保留 1 个核心", "Keep at least 1 core selected").to_string()
                                            } else if let Some(is_e) = topo.logical_cpu_is_e_core(b) {
                                                if is_e {
                                                    tf!("CPU {} · 能效核", "CPU {} · Efficiency core", b)
                                                } else {
                                                    tf!("CPU {} · 性能核", "CPU {} · Performance core", b)
                                                }
                                            } else {
                                                format!("CPU {b}")
                                            };
                                            let resp = resp.on_hover_text(tip).on_hover_cursor(if is_last { egui::CursorIcon::Default } else { egui::CursorIcon::PointingHand });
                                            if resp.clicked() {
                                                *m = limits::toggle_core_mask_bit(*m, b, topo.system_mask);
                                                ed.custom_mask = *m;
                                            }
                                        }
                                    });
                                }
                                ui.horizontal(|ui| {
                                    ui.set_min_height(24.0);
                                    ui.spacing_mut().item_spacing.x = 12.0;
                                    let sel_n = (*m & topo.system_mask).count_ones();
                                    ui.label(txt(tf!("已选 {} / {} 个逻辑核心", "{} of {} logical cores selected", sel_n, topo.logical_cpus), 12.0, TEXT3()));
                                    if link(ui, t("全选", "Select all"), ACCENT()).clicked() && topo.system_mask != 0 {
                                        *m = topo.system_mask;
                                        ed.custom_mask = *m;
                                    }
                                    let e_btn = if topo.is_hybrid { t("仅能效核", "E-cores only") } else { t("末尾核心", "Last cores") };
                                    if link(ui, e_btn, ACCENT()).clicked() {
                                        let em = topo.e_cores_mask & topo.system_mask;
                                        if em != 0 {
                                            *m = em;
                                            ed.custom_mask = *m;
                                        }
                                    }
                                });
                            });
                        });
                    }
                }

                // Companion process scope + extra processes + Detect button (for both BackgroundSaver and Custom).
                if ed.item.limits.preset != LimitPreset::None {
                    let safe_dir_res = cached_safe_dir_check(ctx, &ed.item);
                    let dir_ok = matches!(safe_dir_res, Some(Ok(_)));
                    let dir_reason: Option<String> = match &safe_dir_res {
                        Some(Ok(_)) => None,
                        Some(Err(reason)) => Some(reason.label().to_string()),
                        None => Some(t("需要有效的本地程序路径以启用同目录匹配", "Needs a valid local program path for folder matching").to_string()),
                    };
                    ui.horizontal_top(|ui| {
                        ui.allocate_ui_with_layout(vec2(lw, 28.0), Layout::left_to_right(Align::Center), |ui| {
                            ui.set_min_width(lw);
                            ui.label(txt(t("作用范围", "Scope"), 13.0, TEXT2()));
                        });
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 0.0;
                            if check(ui, t("包含子进程", "Include child processes"), ed.item.limits.include_children).clicked() {
                                ed.item.limits.include_children = !ed.item.limits.include_children;
                            }
                            let r = check_enabled(
                                ui,
                                t("同时限制同安装目录下的伴生进程", "Include companion processes in the same folder"),
                                dir_ok && ed.item.limits.include_install_dir,
                                dir_ok,
                            );
                            if dir_ok && r.clicked() {
                                ed.item.limits.include_install_dir = !ed.item.limits.include_install_dir;
                            }
                            if let Some(why) = dir_reason {
                                ui.add(egui::Label::new(txt(why, 12.0, TEXT3())).wrap());
                                ui.add_space(4.0);
                            }
                        });
                    });
                    row(ui, t("附加进程", "Extra processes"), &mut |ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let detect_btn = egui::Button::new(t("探测关联进程…", "Detect related processes…"))
                                .min_size(vec2(0.0, 28.0));
                            if ui.scope(|ui| {
                                ui.spacing_mut().button_padding = vec2(12.0, 4.0);
                                press(ui, detect_btn)
                            }).inner.clicked() {
                                open_detect = true;
                            }
                            let hint = RichText::new(t(
                                "可选，用逗号分隔，如 OneDrive.Sync.Service.exe",
                                "Optional, comma-separated, e.g. OneDrive.Sync.Service.exe",
                            ))
                            .font(FontId::new(12.0, FontFamily::Proportional));
                            let r = field(
                                ui,
                                egui::TextEdit::singleline(&mut ed.extra_procs_text)
                                    .hint_text(hint)
                                    .margin(FIELD_IN)
                                    .desired_width(ui.available_width().max(120.0))
                                    .font(egui::TextStyle::Monospace),
                            );
                            if r.changed() {
                                ed.item.limits.extra_processes = parse_extra_procs(&ed.extra_procs_text);
                            }
                        });
                    });
                    line(ui);
                }

                row(ui, t("备注", "Notes"), &mut |ui| {
                    field(ui, egui::TextEdit::singleline(&mut ed.item.notes).margin(FIELD_IN).desired_width(wide));
                });
                ui.add_space(8.0);
                if ed.scroll_bottom_frames > 0 {
                    ed.scroll_bottom_frames -= 1;
                    ui.scroll_to_cursor(Some(Align::BOTTOM));
                    ui.ctx().request_repaint();
                }
            });
            dialog_scroll_hairlines(ui, content_x, &form);
            for e in &ed.errors {
                ui.add_space(4.0);
                ui.add(egui::Label::new(txt(e, 12.0, DANGER())).wrap());
            }
            ui.add_space(14.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if primary_button(ui, if ed.is_new { t("添加", "Add") } else { t("保存", "Save") }).on_hover_text("Ctrl+S").clicked() {
                    save = true;
                }
                if button(ui, if ed.leaving { t("放弃更改", "Discard changes") } else { t("取消", "Cancel") }).clicked() {
                    cancel = true;
                }
                if ed.leaving {
                    ui.label(txt(t("有未保存的更改", "You have unsaved changes"), 12.0, WARNING()));
                }
            });
        });
        if open_detect {
            self.open_detect_dialog(ctx);
        } else if save {
            self.save_editor(ctx);
        } else if cancel {
            self.detect = None;
            self.editor = None;
        } else if !detect_open && resp.should_close() {
            // Esc or a click outside: never throws edits away (and ignored while Detect dialog is on top).
            if ed.dirty() {
                ed.leaving = true;
            } else {
                self.detect = None;
                self.editor = None;
            }
        }
    }

    fn save_editor(&mut self, ctx: &egui::Context) {
        let Some(ed) = self.editor.as_mut() else { return };
        let (w, mut errs) = Condition::parse_lines(&ed.wait_for);
        let (r, e2) = Condition::parse_lines(&ed.ready_when);
        errs.extend(e2);
        ed.item.wait_for = w;
        ed.item.ready_when = r;
        ed.item.target.path = clean_editor_path(&ed.item.target.path);
        ed.item.target.work_dir = clean_editor_path(&ed.item.target.work_dir);
        ed.item.limits.extra_processes = parse_extra_procs(&ed.extra_procs_text);
        if ed.item.name.trim().is_empty() {
            errs.push(t("请输入名称。", "Enter a name.").into());
        }
        // Normalize Default preset to ResourceLimits::default() on save for clean v0.6.1-compatible JSON.
        let mut edited = ed.item.clone();
        if edited.limits.preset == LimitPreset::None {
            edited.limits = ResourceLimits::default();
        }
        errs.extend(edited.limits.validate(&edited.name));
        if errs.is_empty() {
            let (deps, is_new, orig) = (ed.deps.clone(), ed.is_new, ed.orig.clone());
            let name = edited.name.clone();
            let mut prev_on_disk: Option<ManagedItem> = None;
            let mut saved_item: Option<ManagedItem> = None;
            let r = ManagedConfig::update(|m| {
                let mut item = edited.clone();
                // Same items as before (stored by id or by name): not an edit.
                let same = deps.len() == orig.depends_on.len() && deps.iter().zip(&orig.depends_on).all(|(a, b)| a == b || m.resolve(b).is_some_and(|x| &x.id == a));
                if !same && deps.iter().any(|d| m.resolve(d).is_some_and(|x| x.pending)) {
                    return Err(t("正在处理所依赖的应用，请稍后重试。", "An app this depends on is being processed. Try again later.").into());
                }
                item.depends_on = if same { orig.depends_on.clone() } else { deps.clone() };
                let (before, end) = (m.validate(), m.next_order(item.group));
                match m.items.iter_mut().find(|i| i.id == item.id) {
                    Some(x) => {
                        if x.pending {
                            return Err(t("正在处理此项目，请稍后重试。", "This item is being processed. Try again later.").into());
                        }
                        prev_on_disk = Some(x.clone());
                        // Only what was edited here; everything else stays as it is on disk by now.
                        macro_rules! merge {
                            ($($f:ident),*) => { $(if item.$f != orig.$f { x.$f = item.$f.clone(); })* };
                        }
                        if x.group != item.group && item.group != orig.group {
                            x.order = end;
                        }
                        merge!(name, target, delay_seconds, timeout_seconds, depends_on, wait_for, ready_when, running_match, auto_reclaim, notes, group, limits);
                        saved_item = Some(x.clone());
                    }
                    None if is_new => {
                        item.order = end;
                        saved_item = Some(item.clone());
                        m.items.push(item);
                    }
                    None => return Err(t("此项目已还原或删除。", "This item was restored or deleted.").into()),
                }
                // What was wrong elsewhere before is no reason to refuse this edit.
                let mut errs: Vec<String> = m.validate().into_iter().filter(|e| !before.contains(e)).collect();
                // (Only the first loop has a message there: this one may hide behind an older one.)
                if errs.is_empty() && m.in_loop(&edited.id, &|_| true) {
                    errs.push(tf!("“{}”不能依赖其自身。", "“{}” can't depend on itself.", edited.name));
                }
                if errs.is_empty() { Ok(()) } else { Err(errs.join("\n")) }
            });
            match r {
                Ok((m, ())) => {
                    self.detect = None;
                    self.editor = None;
                    self.managed = m.clone();
                    self.live_for = None;

                    let live_topo = limits::topology();
                    let prev_effective = prev_on_disk
                        .as_ref()
                        .is_some_and(|p| p.enabled && !p.pending && p.limits.resolve(live_topo).is_some());
                    let next_effective = saved_item
                        .as_ref()
                        .is_some_and(|s| s.enabled && !s.pending && s.limits.resolve(live_topo).is_some());
                    let action = limits::plan_save_action(prev_effective, next_effective);

                    if !self.acts() || action == SaveLimitAction::None || crate::elevate::raised() {
                        if self.acts() && (edited.limits != orig.limits || action != SaveLimitAction::None) {
                            limits::notify_tray_limits_changed();
                        }
                        self.toast(ctx, tf!("已保存“{}”。更改将在下次登录时生效。", "“{}” saved. Changes take effect at next sign-in.", name), Tone::Green, None);
                        return;
                    }

                    // Immediately apply or restore limits on a background thread (never elevates, never UAC).
                    let item_id = edited.id.clone();
                    let saved_cfg = m;
                    let prev_item = prev_on_disk.unwrap_or(orig);
                    let label = if action == SaveLimitAction::Restore {
                        t("正在恢复进程默认设置…", "Restoring default process settings…")
                    } else {
                        t("正在应用资源限制…", "Applying resource limits…")
                    };
                    self.work(
                        ctx,
                        label.into(),
                        false,
                        move || execute_save_limit_action(action, prev_effective, &item_id, &prev_item, &saved_cfg),
                        move |a, ctx, (applied, access_denied, restored)| {
                            a.live_for = None;
                            let (msg, tone) = format_save_limit_toast(&name, action, applied, access_denied, restored);
                            a.toast(ctx, msg, tone, None);
                        },
                    );
                    return;
                }
                Err(e) => errs.extend(e.lines().map(str::to_string)),
            }
        }
        self.editor.as_mut().unwrap().errors = errs;
    }

    fn open_detect_dialog(&mut self, ctx: &egui::Context) {
        let Some(ed) = self.editor.as_ref() else { return };
        let mut item = ed.item.clone();
        item.target.path = clean_editor_path(&item.target.path);
        item.target.work_dir = clean_editor_path(&item.target.work_dir);
        let launch_limits = detect_launch_limits(ed.is_new, &ed.orig);
        let include_install_dir = item.limits.include_install_dir;
        let mut checked_companions: HashSet<String> = HashSet::new();
        let mut checked_other: HashMap<String, String> = HashMap::new();
        for raw in &item.limits.extra_processes {
            let s = raw.trim();
            if s.is_empty() {
                continue;
            }
            if s.contains(['\\', '/']) {
                checked_other.insert(s.to_lowercase(), s.to_string());
            } else {
                let norm = norm_bare_exe(s);
                if !norm.is_empty() {
                    checked_companions.insert(norm);
                }
            }
        }

        // Demo mode loads a synthetic `demo-related.json` fixture and never scans the host PC.
        if self.play.is_some() && core::test_dir().is_none() {
            let demo: limits::RelatedScanResult = std::fs::read_to_string(paths::root().join("demo-related.json"))
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default();
            let has_observed = !demo.newly_appeared_other.is_empty();
            self.detect = Some(DetectDialog {
                item,
                launch_limits,
                result: demo,
                scanning: false,
                scan_rx: None,
                observing: false,
                obs_left_secs: 0,
                obs_cancel: None,
                obs_rx: None,
                obs_error: None,
                include_install_dir,
                checked_companions,
                checked_other,
                has_observed,
            });
            return;
        }

        let (tx, rx) = channel();
        let scan_item = item.clone();
        let c = ctx.clone();
        std::thread::spawn(move || {
            crate::tasks::com_init();
            let res = core::procs::in_session_checked().map(|list| {
                let mut cache = limits::PathCache::new();
                limits::detect_related_static(&scan_item, &[], &list, &mut cache)
            });
            let _ = tx.send(res);
            c.request_repaint();
        });
        self.detect = Some(DetectDialog {
            item,
            launch_limits,
            result: limits::RelatedScanResult::default(),
            scanning: true,
            scan_rx: Some(rx),
            observing: false,
            obs_left_secs: 0,
            obs_cancel: None,
            obs_rx: None,
            obs_error: None,
            include_install_dir,
            checked_companions,
            checked_other,
            has_observed: false,
        });
    }

    fn start_detect_observation(&mut self, ctx: &egui::Context) {
        let Some(d) = self.detect.as_mut() else { return };
        if d.observing {
            return;
        }
        // Demo mode never launches programs or scans the host PC.
        if self.play.is_some() && core::test_dir().is_none() {
            d.has_observed = true;
            return;
        }
        let should_launch = d.result.main_and_children.is_empty();
        if should_launch && crate::elevate::raised() {
            d.obs_error = Some(crate::tray::raised_text().into());
            return;
        }

        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_bg = std::sync::Arc::clone(&cancel);
        let (tx, rx) = channel();
        let item = d.item.clone();
        let mut launch_item = d.item.clone();
        launch_item.limits = d.launch_limits.clone();
        let mut acc = d.result.clone();
        let c = ctx.clone();

        d.observing = true;
        d.obs_left_secs = 15;
        d.obs_cancel = Some(cancel);
        d.obs_rx = Some(rx);
        d.obs_error = None;
        d.has_observed = true;

        std::thread::spawn(move || {
            use orchestrate::Launcher;
            crate::tasks::com_init();
            let t0 = match limits::ProcessSnapshot::capture() {
                Ok(s) => s,
                Err(e) => {
                    let _ = tx.send(DetectObsMsg::Error(e));
                    c.request_repaint();
                    return;
                }
            };
            if should_launch {
                if crate::elevate::raised() {
                    let _ = tx.send(DetectObsMsg::Error(crate::tray::raised_text().into()));
                    c.request_repaint();
                    return;
                }
                let lock = orchestrate::launch_lock(&item, std::time::Duration::from_secs(2));
                match lock {
                    Ok(_guard) => {
                        match orchestrate::SilentLauncher.find_running(&item) {
                            Ok(Some(_)) => {}
                            Ok(None) => {
                                if let Err(e) = orchestrate::SilentLauncher.launch(&launch_item) {
                                    let _ = tx.send(DetectObsMsg::Error(tf!("无法启动应用：{}", "Couldn't start the app: {}", e)));
                                    c.request_repaint();
                                    return;
                                }
                            }
                            Err(e) => {
                                let _ = tx.send(DetectObsMsg::Error(e));
                                c.request_repaint();
                                return;
                            }
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(DetectObsMsg::Error(e));
                        c.request_repaint();
                        return;
                    }
                }
            }
            let mut cache = limits::PathCache::new();
            for elapsed in 1..=15u8 {
                for _ in 0..10 {
                    if cancel_bg.load(std::sync::atomic::Ordering::SeqCst) {
                        return;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                if cancel_bg.load(std::sync::atomic::Ordering::SeqCst) {
                    return;
                }
                if let Ok(list) = core::procs::in_session_checked() {
                    cache.prune(&list);
                    let snap = limits::diff_observation_snapshot(&item, &[], &t0, &list, &mut cache);
                    merge_related_results(&mut acc, snap);
                }
                if tx.send(DetectObsMsg::Progress { left_secs: 15 - elapsed, result: acc.clone() }).is_err() {
                    return;
                }
                c.request_repaint();
            }
            let _ = tx.send(DetectObsMsg::Done { result: acc });
            c.request_repaint();
        });
    }

    fn detect_window(&mut self, ctx: &egui::Context) {
        if self.detect.is_none() {
            return;
        }
        // Drain background static scan / observation updates before rendering.
        if let Some(d) = self.detect.as_mut() {
            if let Some(rx) = &d.scan_rx {
                if let Ok(r) = rx.try_recv() {
                    d.scanning = false;
                    d.scan_rx = None;
                    match r {
                        Ok(res) => d.result = res,
                        Err(e) => d.obs_error = Some(e),
                    }
                }
            }
            let mut finished = false;
            if let Some(rx) = &d.obs_rx {
                while let Ok(msg) = rx.try_recv() {
                    match msg {
                        DetectObsMsg::Progress { left_secs, result } => {
                            d.obs_left_secs = left_secs;
                            d.result = result;
                        }
                        DetectObsMsg::Done { result } => {
                            d.result = result;
                            d.observing = false;
                            d.obs_left_secs = 0;
                            finished = true;
                        }
                        DetectObsMsg::Error(e) => {
                            d.obs_error = Some(e);
                            d.observing = false;
                            d.obs_left_secs = 0;
                            finished = true;
                        }
                    }
                }
            }
            if finished {
                d.obs_rx = None;
                d.obs_cancel = None;
            }
        }

        let include_children = self.editor.as_ref().is_none_or(|ed| ed.item.limits.include_children);
        let Some(d) = self.detect.as_mut() else { return };
        let (mut close, mut apply, mut start_obs, mut stop_obs) = (false, false, false, false);
        let resp = dialog("detect", ctx, 580.0, |ui| {
            ui.horizontal(|ui| {
                ui.label(sbt(t("探测关联进程", "Detect related processes"), 17.0, TEXT()));
                if !d.item.name.trim().is_empty() {
                    ui.label(txt(format!("· {}", d.item.name.trim()), 13.0, TEXT3()));
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let clicked = ui.scope(|ui| {
                        ui.spacing_mut().button_padding = vec2(0.0, 0.0);
                        let close_btn = egui::Button::new(ico(I_CLOSE, 13.0, TEXT2()))
                            .frame_when_inactive(false)
                            .min_size(vec2(22.0, 22.0));
                        feel(ui, Feel::Icon, |ui| ui.add(close_btn)).0.on_hover_text(t("关闭 (Esc)", "Close (Esc)")).clicked()
                    }).inner;
                    if clicked {
                        close = true;
                    }
                });
            });
            ui.add_space(12.0);
            let content_x = ui.available_rect_before_wrap().x_range();

            let body = dialog_scroll_area(ui, "detect_scroll", (ctx.content_rect().height() - 180.0).clamp(200.0, 480.0), |ui| {
                if d.scanning {
                        ui.add_space(16.0);
                        ui.horizontal(|ui| {
                            busy_mark(ui);
                            ui.label(txt(t("正在扫描运行中的进程…", "Scanning running processes…"), 13.0, TEXT2()));
                        });
                        ui.add_space(16.0);
                        return;
                    }

                    let group_box = || {
                        Frame::new()
                            .fill(SURFACE())
                            .stroke(Stroke::new(1.0, BORDER()))
                            .corner_radius(8)
                            .inner_margin(Margin::symmetric(12, 8))
                    };

                    // Group 1: Main process & multi-level child tree (read-only)
                    ui.horizontal(|ui| {
                        ui.label(sbt(t("主进程与子进程树", "Main process and child tree"), 12.0, TEXT2()));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let note = if include_children {
                                t("已由“包含子进程”自动覆盖", "Automatically covered by “Include child processes”")
                            } else {
                                t("在编辑页勾选“包含子进程”即可自动覆盖", "Check “Include child processes” in Edit to cover")
                            };
                            ui.label(txt(note, 11.0, TEXT3()));
                        });
                    });
                    ui.add_space(3.0);
                    group_box().show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().interact_size.y = 20.0;
                        if d.result.main_and_children.is_empty() {
                            ui.label(txt(t("当前未检测到运行中的主进程。", "Main process isn't currently running."), 12.0, TEXT3()));
                        } else {
                            ui.spacing_mut().item_spacing.y = 3.0;
                            for p in &d.result.main_and_children {
                                ui.horizontal(|ui| {
                                    ui.set_min_height(20.0);
                                    if p.depth > 0 {
                                        ui.add_space(((p.depth - 1).min(5) as f32) * 16.0 + 4.0);
                                        let (cr, _) = ui.allocate_exact_size(vec2(10.0, 18.0), Sense::hover());
                                        let stroke = Stroke::new(1.0, BORDER_STRONG());
                                        let x = cr.left() + 3.0;
                                        let cy = cr.center().y;
                                        ui.painter().line_segment([egui::pos2(x, cr.top() + 1.0), egui::pos2(x, cy)], stroke);
                                        ui.painter().line_segment([egui::pos2(x, cy), egui::pos2(cr.right(), cy)], stroke);
                                    }
                                    ui.label(RichText::new(format!("PID {}", p.pid)).font(FontId::new(12.0, FontFamily::Monospace)).color(TEXT3()));
                                    ui.label(txt("·", 12.0, TEXT3()));
                                    let name_rt = if p.depth == 0 {
                                        sbt(&p.name, 13.0, TEXT())
                                    } else {
                                        txt(&p.name, 12.0, TEXT2())
                                    };
                                    let r = ui.add(egui::Label::new(name_rt).truncate());
                                    if let Some(path) = &p.path {
                                        r.on_hover_text(path);
                                    }
                                });
                            }
                        }
                    });
                    ui.add_space(10.0);

                    // Group 2: Same install-folder companion processes
                    ui.horizontal(|ui| {
                        ui.label(sbt(t("同安装目录伴生进程", "Companion processes in the same folder"), 12.0, TEXT2()));
                        if let Some(dir) = &d.result.install_dir {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.add(egui::Label::new(RichText::new(short(dir, 44)).font(FontId::new(11.0, FontFamily::Monospace)).color(TEXT3())).truncate())
                                    .on_hover_text(dir);
                            });
                        }
                    });
                    ui.add_space(3.0);
                    group_box().show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        if let Some(reason) = d.result.install_dir_unsafe {
                            ui.horizontal_top(|ui| {
                                ui.label(ico(I_WARN, 13.0, WARNING()));
                                ui.add(egui::Label::new(txt(reason.label(), 12.0, TEXT2())).wrap());
                            });
                        } else if d.result.install_dir.is_none() {
                            ui.add(egui::Label::new(txt(t("需要有效的本地程序路径以识别同安装目录伴生进程。", "A valid local program path is needed to identify companions in the same folder."), 12.0, TEXT3())).wrap());
                        } else {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            if check(
                                ui,
                                t("同时限制同安装目录下的伴生进程（推荐）", "Include companion processes in the same folder (recommended)"),
                                d.include_install_dir,
                            )
                            .clicked()
                            {
                                d.include_install_dir = !d.include_install_dir;
                            }
                            if d.result.install_dir_companions.is_empty() {
                                ui.label(txt(t("当前未发现其他同目录运行中进程。", "No other running processes found in this folder."), 12.0, TEXT3()));
                            } else {
                                ui.spacing_mut().interact_size.y = 22.0;
                                let mut seen_names: HashSet<String> = HashSet::new();
                                for p in &d.result.install_dir_companions {
                                    let disp = p.rel_path.as_deref().unwrap_or(&p.name);
                                    let key = norm_bare_exe(&p.name);
                                    if d.include_install_dir {
                                        ui.horizontal(|ui| {
                                            ui.set_min_height(22.0);
                                            ui.add_space(4.0);
                                            ui.label(ico(I_CHECK, 11.0, SUCCESS()));
                                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                ui.add(egui::Label::new(txt(t("已覆盖", "Covered"), 11.0, TEXT3())).wrap_mode(egui::TextWrapMode::Extend));
                                                ui.add(egui::Label::new(txt("·", 11.0, TEXT3())).wrap_mode(egui::TextWrapMode::Extend));
                                                ui.add(egui::Label::new(RichText::new(format!("PID {}", p.pid)).font(FontId::new(11.0, FontFamily::Monospace)).color(TEXT3())).wrap_mode(egui::TextWrapMode::Extend));
                                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                                    let r = ui.add(egui::Label::new(RichText::new(disp).font(FontId::new(12.0, FontFamily::Monospace)).color(TEXT())).truncate());
                                                    if let Some(path) = &p.path {
                                                        r.on_hover_text(path);
                                                    }
                                                });
                                            });
                                        });
                                    } else if seen_names.insert(key.clone()) {
                                        let on = d.checked_companions.contains(&key);
                                        ui.horizontal(|ui| {
                                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                ui.add(egui::Label::new(RichText::new(format!("PID {}", p.pid)).font(FontId::new(11.0, FontFamily::Monospace)).color(TEXT3())).wrap_mode(egui::TextWrapMode::Extend));
                                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                                    let r = check_trunc(ui, disp, on, true);
                                                    let r = if let Some(path) = &p.path { r.on_hover_text(path) } else { r };
                                                    if r.clicked() {
                                                        if on {
                                                            d.checked_companions.remove(&key);
                                                        } else {
                                                            d.checked_companions.insert(key.clone());
                                                        }
                                                    }
                                                });
                                            });
                                        });
                                    }
                                }
                            }
                        }
                    });

                    // Group 3: Other new processes during observation (cross-folder, unchecked by default)
                    if d.has_observed || d.observing || !d.result.newly_appeared_other.is_empty() {
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.label(sbt(t("期间新出现的其他进程（跨目录）", "Other new processes during observation (other folders)"), 12.0, TEXT2()));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(txt(t("请核对后再勾选", "Review before selecting"), 11.0, WARNING()));
                            });
                        });
                        ui.add_space(3.0);
                        group_box().show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 3.0;
                            ui.add(egui::Label::new(txt(t("默认不勾选。已自动排除通用宿主与 LogonLoom，避免误限观察期间打开的其他软件。", "Unchecked by default. Generic hosts and LogonLoom are excluded so unrelated apps aren't limited by mistake."), 11.0, TEXT3())).wrap());
                            if d.result.newly_appeared_other.is_empty() {
                                ui.label(txt(t("观察期间未发现其他跨目录新进程。", "No other new processes appeared during observation."), 12.0, TEXT3()));
                            } else {
                                let mut seen_other: HashSet<String> = HashSet::new();
                                for p in &d.result.newly_appeared_other {
                                    let candidate = p.path.clone().unwrap_or_else(|| p.name.clone());
                                    let key = candidate.to_lowercase();
                                    if !seen_other.insert(key.clone()) {
                                        continue;
                                    }
                                    let on = d.checked_other.contains_key(&key);
                                    ui.horizontal(|ui| {
                                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                            ui.add(egui::Label::new(RichText::new(format!("PID {}", p.pid)).font(FontId::new(11.0, FontFamily::Monospace)).color(TEXT3())).wrap_mode(egui::TextWrapMode::Extend));
                                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                                let r = check_trunc(ui, &p.name, on, false);
                                                let r = if let Some(path) = &p.path { r.on_hover_text(path) } else { r };
                                                if r.clicked() {
                                                    if on {
                                                        d.checked_other.remove(&key);
                                                    } else {
                                                        d.checked_other.insert(key.clone(), candidate.clone());
                                                    }
                                                }
                                                if let Some(path) = &p.path {
                                                    ui.add(egui::Label::new(RichText::new(path).font(FontId::new(11.0, FontFamily::Monospace)).color(TEXT3())).truncate())
                                                        .on_hover_text(path);
                                                }
                                            });
                                        });
                                    });
                                }
                            }
                        });
                    }
            });
            dialog_scroll_hairlines(ui, content_x, &body);
            if let Some(err) = &d.obs_error {
                ui.add_space(6.0);
                ui.add(egui::Label::new(txt(err, 12.0, DANGER())).wrap());
            }
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if d.observing {
                    busy_mark(ui);
                    ui.label(txt(tf!("观察中，剩余 {} 秒", "Observing, {} s left", d.obs_left_secs), 12.0, TEXT2()));
                    if button(ui, t("停止观察", "Stop")).clicked() {
                        stop_obs = true;
                    }
                } else {
                    let has_main = !d.result.main_and_children.is_empty();
                    let lbl = if has_main {
                        t("观察 15 秒新出现的进程", "Observe new processes for 15 s")
                    } else {
                        t("启动并观察 15 秒", "Launch and observe 15 s")
                    };
                    ui.add_enabled_ui(!d.scanning, |ui| {
                        if button(ui, lbl).clicked() {
                            start_obs = true;
                        }
                    });
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if primary_button(ui, t("应用勾选", "Apply selection")).clicked() {
                        apply = true;
                    }
                    if button(ui, t("取消", "Cancel")).clicked() {
                        close = true;
                    }
                });
            });
        });

        if stop_obs {
            if let Some(d) = self.detect.as_mut() {
                if let Some(c) = d.obs_cancel.take() {
                    c.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                d.observing = false;
                d.obs_left_secs = 0;
                d.obs_rx = None;
            }
        } else if start_obs {
            self.start_detect_observation(ctx);
        } else if apply {
            if let Some(d) = self.detect.take() {
                if let Some(ed) = self.editor.as_mut() {
                    if d.result.install_dir.is_some() && d.result.install_dir_unsafe.is_none() {
                        ed.item.limits.include_install_dir = d.include_install_dir;
                    }
                    ed.item.limits.extra_processes = apply_detect_extras(
                        &ed.item.limits.extra_processes,
                        &d.result,
                        d.include_install_dir,
                        &d.checked_companions,
                        &d.checked_other,
                    );
                    ed.extra_procs_text = extra_procs_to_text(&ed.item.limits.extra_processes);
                }
            }
        } else if close || resp.should_close() {
            self.detect = None;
        }
    }
}

fn norm_bare_exe(s: &str) -> String {
    let base = limits::exe_basename_lower(s);
    if base.is_empty() || base.ends_with(".exe") {
        base
    } else {
        format!("{base}.exe")
    }
}

/// Merge checked Group 2 (bare companion names) and Group 3 (cross-folder paths/names) into
/// `existing`, preserving unrelated manual entries (including full-path entries that share a Group 2 basename).
fn apply_detect_extras(
    existing: &[String],
    result: &limits::RelatedScanResult,
    include_install_dir: bool,
    checked_companions: &HashSet<String>,
    checked_other: &HashMap<String, String>,
) -> Vec<String> {
    let shown_comp: HashSet<String> = result
        .install_dir_companions
        .iter()
        .map(|p| norm_bare_exe(&p.name))
        .collect();
    let shown_other: HashSet<String> = result
        .newly_appeared_other
        .iter()
        .map(|p| p.path.as_deref().unwrap_or(&p.name).to_lowercase())
        .collect();
    let mut next_extras: Vec<String> = existing
        .iter()
        .filter(|raw| {
            let s = raw.trim();
            let low = s.to_lowercase();
            let is_path = s.contains(['\\', '/']);
            let base = norm_bare_exe(s);
            (is_path || !shown_comp.contains(&base)) && !shown_other.contains(&low)
        })
        .cloned()
        .collect();
    let mut seen_lower: HashSet<String> = next_extras.iter().map(|s| s.to_lowercase()).collect();
    let mut seen_bare: HashSet<String> = next_extras
        .iter()
        .filter(|s| !s.contains(['\\', '/']))
        .map(|s| norm_bare_exe(s))
        .collect();
    if !include_install_dir {
        for p in &result.install_dir_companions {
            let key = norm_bare_exe(&p.name);
            if checked_companions.contains(&key)
                && limits::sanitize_detected_extra(
                    &p.name,
                    false,
                    limits::is_generic_host_name(&p.name),
                    limits::is_critical_process(&p.name),
                )
                && seen_bare.insert(key)
            {
                seen_lower.insert(p.name.to_lowercase());
                next_extras.push(p.name.clone());
            }
        }
    }
    for p in &result.newly_appeared_other {
        let cand = p.path.clone().unwrap_or_else(|| p.name.clone());
        let key = cand.to_lowercase();
        if let Some(val) = checked_other.get(&key) {
            let is_path = val.contains(['\\', '/']);
            if limits::sanitize_detected_extra(
                val,
                is_path,
                limits::is_generic_host_name(val),
                limits::is_critical_process(val),
            ) && seen_lower.insert(val.to_lowercase())
            {
                next_extras.push(val.clone());
            }
        }
    }
    next_extras
}

/// Cached per-frame safe-install-dir check for `editor_window` to avoid repeated `.lnk` / `GetLongPathNameW` syscalls.
fn cached_safe_dir_check(
    ctx: &egui::Context,
    item: &ManagedItem,
) -> Option<Result<String, limits::UnsafeInstallDirReason>> {
    type CacheVal = ((u8, String, String), Option<Result<String, limits::UnsafeInstallDirReason>>);
    let kind_code = match item.target.kind {
        TargetKind::Exe => 0,
        TargetKind::Shortcut => 1,
        TargetKind::Script => 2,
        TargetKind::Task => 3,
    };
    let key = (kind_code, item.target.path.clone(), item.running_match.clone());
    let id = Id::new("editor_safe_dir_cache");
    if let Some((cached_key, cached_res)) = ctx.data(|d| d.get_temp::<CacheVal>(id)) {
        if cached_key == key {
            return cached_res;
        }
    }
    let res = limits::anchor_install_dir(item).map(|(dir, exe)| limits::check_safe_install_dir(&dir, &exe));
    ctx.data_mut(|d| d.insert_temp::<CacheVal>(id, (key, res.clone())));
    res
}

fn bg_saver_summary(topo: &CpuTopology) -> String {
    let idx = topo.single_core_index().unwrap_or(0);
    if topo.is_hybrid {
        tf!(
            "空闲优先级 · 效率模式 · 极低磁盘 I/O · 单能效核（CPU {}）",
            "Idle priority · Efficiency mode · Very low disk I/O · Single efficiency core (CPU {})",
            idx
        )
    } else {
        tf!(
            "空闲优先级 · 效率模式 · 极低磁盘 I/O · 单核（CPU {}）",
            "Idle priority · Efficiency mode · Very low disk I/O · Single core (CPU {})",
            idx
        )
    }
}

fn affinity_dropdown_label(a: &CpuAffinity, topo: &CpuTopology) -> &'static str {
    match a {
        CpuAffinity::All => t("不限", "All cores"),
        CpuAffinity::EfficiencyCores => {
            if topo.is_hybrid {
                t("仅能效核", "Efficiency cores")
            } else {
                t("末尾核心", "Last cores")
            }
        }
        CpuAffinity::SingleCore => {
            if topo.is_hybrid {
                t("单能效核", "Single efficiency core")
            } else {
                t("单核", "Single core")
            }
        }
        CpuAffinity::Mask(_) => t("指定核心", "Specific cores"),
    }
}

fn limits_row_summary(limits: &ResourceLimits, topo: &CpuTopology) -> Option<String> {
    let ep = limits.resolve(topo)?;
    if limits.preset == LimitPreset::BackgroundSaver {
        return Some(t("后台节能 · 单核", "Background saver · Single core").into());
    }
    let mut parts: Vec<String> = vec![];
    match ep.priority {
        CpuPriority::Default => {}
        CpuPriority::Idle => parts.push(t("空闲优先级", "Idle priority").into()),
        CpuPriority::BelowNormal => parts.push(t("低于正常优先级", "Below normal priority").into()),
        CpuPriority::Normal => parts.push(t("正常优先级", "Normal priority").into()),
        CpuPriority::AboveNormal => parts.push(t("高于正常优先级", "Above normal priority").into()),
        CpuPriority::High => parts.push(t("高优先级", "High priority").into()),
    }
    if ep.efficiency_mode {
        parts.push(t("效率模式", "Efficiency mode").into());
    }
    match ep.io_priority {
        IoPriority::Default => {}
        IoPriority::Low => parts.push(t("低 I/O", "Low I/O").into()),
        IoPriority::VeryLow => parts.push(t("极低 I/O", "Very low I/O").into()),
    }
    if ep.affinity_mask.is_some() {
        match limits.affinity {
            CpuAffinity::All => {}
            CpuAffinity::EfficiencyCores => parts.push(
                if topo.is_hybrid {
                    t("能效核", "Efficiency cores")
                } else {
                    t("末尾核心", "Last cores")
                }
                .into(),
            ),
            CpuAffinity::SingleCore => parts.push(
                if topo.is_hybrid {
                    t("单能效核", "Single E-core")
                } else {
                    t("单核", "Single core")
                }
                .into(),
            ),
            CpuAffinity::Mask(m) => {
                let n = (m & topo.system_mask).count_ones();
                parts.push(if n == 1 {
                    t("1 核心", "1 core").into()
                } else {
                    tf!("{} 核心", "{} cores", n)
                });
            }
        }
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn limits_row_tooltip(
    limits: &ResourceLimits,
    topo: &CpuTopology,
    live: Option<&limits::ItemLimitsCheckJson>,
) -> String {
    let Some(ep) = limits.resolve(topo) else {
        return String::new();
    };
    let mut lines = vec![
        tf!("资源限制：{}", "Resource limits: {}", limits.preset.label()),
        tf!("进程优先级：{}", "Process priority: {}", ep.priority.label()),
        tf!(
            "效率模式：{}",
            "Efficiency mode: {}",
            if ep.efficiency_mode { t("开", "On") } else { t("关", "Off") }
        ),
        tf!("磁盘 I/O：{}", "Disk I/O: {}", ep.io_priority.label()),
    ];
    let aff_line = match ep.affinity_mask {
        None => t("CPU 核心：不限", "CPU cores: All cores").to_string(),
        Some(mask) => {
            let mode_lbl = if limits.preset == LimitPreset::BackgroundSaver {
                affinity_dropdown_label(&CpuAffinity::SingleCore, topo)
            } else {
                affinity_dropdown_label(&limits.affinity, topo)
            };
            tf!("CPU 核心：{}（{}）", "CPU cores: {} ({})", mode_lbl, CpuTopology::format_mask_cpus(mask))
        }
    };
    lines.push(aff_line);

    let mut scope: Vec<String> = vec![];
    if limits.include_children {
        scope.push(t("包含子进程", "Include child processes").into());
    }
    if limits.include_install_dir {
        scope.push(t("同安装目录伴生进程", "Same-folder companions").into());
    }
    if !limits.extra_processes.is_empty() {
        scope.push(tf!("附加：{}", "Extra: {}", limits.extra_processes.join(", ")));
    }
    if !scope.is_empty() {
        lines.push(tf!("作用范围：{}", "Scope: {}", scope.join(t("、", ", "))));
    }

    if let Some(info) = live {
        if !info.matched_processes.is_empty() {
            let total = info.matched_processes.len();
            let ok = info.matched_processes.iter().filter(|p| p.compliant).count();
            let denied = info.matched_processes.iter().filter(|p| p.access_denied).count();
            let mut st = tf!("当前匹配：{} 个进程（{} 个已受限", "Matched now: {} processes ({} compliant", total, ok);
            if denied > 0 {
                st.push_str(&tf!("，{} 个管理员进程无法限制", ", {} administrator processes skipped", denied));
            }
            st.push_str(t("）", ")"));
            lines.push(st);
        }
    }
    lines.join("\n")
}

fn merge_related_results(acc: &mut limits::RelatedScanResult, cur: limits::RelatedScanResult) {
    acc.install_dir = cur.install_dir;
    acc.install_dir_unsafe = cur.install_dir_unsafe;

    let mut main_keys: HashSet<(u32, i64)> = acc.main_and_children.iter().map(|p| (p.pid, p.create_time)).collect();
    for p in cur.main_and_children {
        if main_keys.insert((p.pid, p.create_time)) {
            acc.main_and_children.push(p);
        }
    }

    let mut comp_keys: HashSet<(u32, i64)> = acc.install_dir_companions.iter().map(|p| (p.pid, p.create_time)).collect();
    for p in cur.install_dir_companions {
        let k = (p.pid, p.create_time);
        if !main_keys.contains(&k) && comp_keys.insert(k) {
            acc.install_dir_companions.push(p);
        }
    }
    acc.install_dir_companions.retain(|p| !main_keys.contains(&(p.pid, p.create_time)));

    let mut other_keys: HashSet<(u32, i64)> = acc.newly_appeared_other.iter().map(|p| (p.pid, p.create_time)).collect();
    for p in cur.newly_appeared_other {
        let k = (p.pid, p.create_time);
        if !main_keys.contains(&k) && !comp_keys.contains(&k) && other_keys.insert(k) {
            acc.newly_appeared_other.push(p);
        }
    }
    acc.newly_appeared_other.retain(|p| {
        let k = (p.pid, p.create_time);
        !main_keys.contains(&k) && !comp_keys.contains(&k)
    });
}

fn is_state_non_default(st: &limits::ProcessLimitState) -> bool {
    use windows::Win32::System::Threading::NORMAL_PRIORITY_CLASS;
    st.eco_qos == Some(true)
        || st.priority_class != NORMAL_PRIORITY_CLASS.0
        || st.io_priority.is_some_and(|v| v != 2)
        || st.affinity_mask.is_some_and(|m| st.system_affinity_mask != 0 && m != st.system_affinity_mask)
}

fn clean_editor_path(s: &str) -> String {
    s.trim().trim_matches('"').trim().to_string()
}

/// Limits used if `DetectDialog` launches an item prior to saving: saved `orig.limits` (or default for a new item),
/// so unsaved draft limits never leak onto a process if the user later cancels.
fn detect_launch_limits(is_new: bool, orig: &ManagedItem) -> ResourceLimits {
    if is_new {
        ResourceLimits::default()
    } else {
        orig.limits.clone()
    }
}

/// Background worker for `save_editor` / standalone disable / standalone release: applies or restores limits
/// immediately without blocking UI or triggering UAC, coordinating cleanly with the resident tray's Job Object
/// ownership and preserving cross-item ownership.
fn execute_save_limit_action(
    action: SaveLimitAction,
    prev_effective: bool,
    item_id: &str,
    prev_item: &ManagedItem,
    saved_cfg: &ManagedConfig,
) -> (usize, usize, usize) {
    if crate::elevate::raised() {
        return (0, 0, 0);
    }
    let has_tray = crate::tray::find_tray().is_some();
    match action {
        SaveLimitAction::None => (0, 0, 0),
        SaveLimitAction::Apply => {
            if prev_effective && has_tray {
                // Let the resident tray update/clear any tracking Job Object limits first so relaxed settings aren't clamped.
                limits::notify_tray_limits_changed();
                std::thread::sleep(std::time::Duration::from_millis(180));
            }
            let topo = limits::topology();
            let prev_policy = prev_effective.then(|| prev_item.limits.resolve(topo)).flatten();
            let new_item = saved_cfg.items.iter().find(|i| i.id == item_id);
            let new_policy = new_item.and_then(|i| i.limits.resolve(topo));
            let only = HashSet::from([item_id.to_string()]);

            let run_pass = || -> (usize, HashSet<u32>, bool) {
                let mut applied = 0usize;
                let mut denied_pids: HashSet<u32> = HashSet::new();
                let mut any_failed = false;
                if let Ok(list) = core::procs::in_session_checked() {
                    let mut cache = limits::PathCache::new();
                    let active_owners = limits::compute_active_owners(saved_cfg, None, &list, &mut cache);
                    if prev_effective {
                        if let (Some(ni), Some(np)) = (new_item, new_policy.as_ref()) {
                            let (relaxed_reps, dropped_reps) = limits::apply_item_transition_delta(
                                Some(prev_item),
                                prev_policy.as_ref(),
                                &[],
                                ni,
                                np,
                                &active_owners,
                                &list,
                                &mut cache,
                            );
                            for r in relaxed_reps.into_iter().chain(dropped_reps) {
                                match r.outcome {
                                    limits::ApplyOutcome::AccessDenied => {
                                        denied_pids.insert(r.pid);
                                    }
                                    limits::ApplyOutcome::Failed(_) => {
                                        any_failed = true;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    for rep in limits::apply_config_limits_with_procs(saved_cfg, Some(&only), None, &list, &mut cache) {
                        applied += rep.applied + rep.already_compliant;
                        if rep.failed > 0 {
                            any_failed = true;
                        }
                        for p in rep.processes {
                            if matches!(p.outcome, limits::ApplyOutcome::AccessDenied) {
                                denied_pids.insert(p.pid);
                            }
                        }
                    }
                }
                (applied, denied_pids, any_failed)
            };

            let (mut applied, mut denied_pids, any_failed) = run_pass();
            if any_failed && prev_effective && has_tray {
                // One brief retry in case the tray was still updating its tracking Job Object.
                std::thread::sleep(std::time::Duration::from_millis(120));
                let (a2, d2, _) = run_pass();
                applied = a2;
                denied_pids = d2;
            }
            limits::notify_tray_limits_changed();
            (applied, denied_pids.len(), 0)
        }
        SaveLimitAction::Restore => {
            // Record currently non-default matched PIDs (excluding PIDs owned by other active items)
            // before waking the tray to clear its Job Object & restore.
            let mut pre_non_default: HashSet<u32> = HashSet::new();
            if has_tray {
                if let Ok(pre_list) = core::procs::in_session_checked() {
                    let mut pre_cache = limits::PathCache::new();
                    let pre_active_owned = limits::compute_active_owned_pids(saved_cfg, None, &pre_list, &mut pre_cache);
                    let pre_by_pid: HashMap<u32, &core::procs::Proc> = pre_list.iter().map(|p| (p.pid, p)).collect();
                    let matched = limits::collect_item_matches(prev_item, &prev_item.limits, &[], &pre_list, &mut pre_cache);
                    for pid in matched.into_keys() {
                        if !limits::should_restore_pid(true, pre_active_owned.contains(&pid)) {
                            continue;
                        }
                        let expected_ct = pre_by_pid.get(&pid).map(|p| p.create_time);
                        if limits::read_process_state_checked(pid, expected_ct).is_ok_and(|st| is_state_non_default(&st)) {
                            pre_non_default.insert(pid);
                        }
                    }
                }
                limits::notify_tray_limits_changed();
                std::thread::sleep(std::time::Duration::from_millis(180));
            }
            let mut restored = 0usize;
            let mut denied = 0usize;
            if let Ok(list) = core::procs::in_session_checked() {
                let mut cache = limits::PathCache::new();
                let active_owned = limits::compute_active_owned_pids(saved_cfg, None, &list, &mut cache);
                for r in limits::restore_item_processes(prev_item, &[], &active_owned, &list, &mut cache) {
                    match r.outcome {
                        limits::ApplyOutcome::Restored => restored += 1,
                        limits::ApplyOutcome::AlreadyCompliant if pre_non_default.contains(&r.pid) => restored += 1,
                        limits::ApplyOutcome::AccessDenied => denied += 1,
                        _ => {}
                    }
                }
            }
            limits::notify_tray_limits_changed();
            (0, denied, restored)
        }
    }
}

fn format_disable_restore_toast(name: &str, access_denied: usize, restored: usize) -> Option<(String, Tone)> {
    if access_denied > 0 {
        let msg = if restored > 0 {
            if access_denied == 1 {
                tf!(
                    "已禁用“{}”，已恢复 {} 个进程；1 个管理员进程无法由普通权限恢复。",
                    "“{}” disabled. Defaults restored for {}; 1 administrator process can't be changed without administrator rights.",
                    name,
                    restored
                )
            } else {
                tf!(
                    "已禁用“{}”，已恢复 {} 个进程；{} 个管理员进程无法由普通权限恢复。",
                    "“{}” disabled. Defaults restored for {}; {} administrator processes can't be changed without administrator rights.",
                    name,
                    restored,
                    access_denied
                )
            }
        } else if access_denied == 1 {
            tf!(
                "已禁用“{}”。1 个管理员进程无法由普通权限恢复。",
                "“{}” disabled. 1 administrator process can't be changed without administrator rights.",
                name
            )
        } else {
            tf!(
                "已禁用“{}”。{} 个管理员进程无法由普通权限恢复。",
                "“{}” disabled. {} administrator processes can't be changed without administrator rights.",
                name,
                access_denied
            )
        };
        Some((msg, Tone::Yellow))
    } else if restored > 0 {
        let msg = if restored == 1 {
            tf!("已禁用“{}”，已恢复 1 个运行中进程的默认设置。", "“{}” disabled. Defaults restored for 1 running process.", name)
        } else {
            tf!("已禁用“{}”，已恢复 {} 个运行中进程的默认设置。", "“{}” disabled. Defaults restored for {} running processes.", name, restored)
        };
        Some((msg, Tone::Green))
    } else {
        None
    }
}

fn format_save_limit_toast(
    name: &str,
    action: SaveLimitAction,
    applied: usize,
    access_denied: usize,
    restored: usize,
) -> (String, Tone) {
    match limits::classify_save_toast(action, applied, access_denied, restored) {
        SaveToastKind::AppliedRunning => {
            let msg = if applied == 1 {
                tf!("已保存“{}”，已限制 1 个正在运行的进程。", "“{}” saved. 1 running process limited.", name)
            } else {
                tf!("已保存“{}”，已限制 {} 个正在运行的进程。", "“{}” saved. {} running processes limited.", name, applied)
            };
            (msg, Tone::Green)
        }
        SaveToastKind::RestoredRunning => {
            let msg = if restored == 1 {
                tf!("已保存“{}”，已恢复 1 个运行中进程的默认设置。", "“{}” saved. Defaults restored for 1 running process.", name)
            } else {
                tf!("已保存“{}”，已恢复 {} 个运行中进程的默认设置。", "“{}” saved. Defaults restored for {} running processes.", name, restored)
            };
            (msg, Tone::Green)
        }
        SaveToastKind::AccessDenied => {
            let msg = match action {
                SaveLimitAction::Apply if applied > 0 => {
                    if access_denied == 1 {
                        tf!(
                            "已保存“{}”，已限制 {} 个进程；1 个管理员进程无法由普通权限限制。",
                            "“{}” saved. {} processes limited; 1 administrator process can't be limited without administrator rights.",
                            name,
                            applied
                        )
                    } else {
                        tf!(
                            "已保存“{}”，已限制 {} 个进程；{} 个管理员进程无法由普通权限限制。",
                            "“{}” saved. {} processes limited; {} administrator processes can't be limited without administrator rights.",
                            name,
                            applied,
                            access_denied
                        )
                    }
                }
                SaveLimitAction::Restore if restored > 0 => {
                    if access_denied == 1 {
                        tf!(
                            "已保存“{}”，已恢复 {} 个进程；1 个管理员进程无法由普通权限恢复。",
                            "“{}” saved. Defaults restored for {}; 1 administrator process can't be changed without administrator rights.",
                            name,
                            restored
                        )
                    } else {
                        tf!(
                            "已保存“{}”，已恢复 {} 个进程；{} 个管理员进程无法由普通权限恢复。",
                            "“{}” saved. Defaults restored for {}; {} administrator processes can't be changed without administrator rights.",
                            name,
                            restored,
                            access_denied
                        )
                    }
                }
                _ => {
                    if access_denied == 1 {
                        tf!(
                            "已保存“{}”。1 个管理员进程无法由普通权限限制。",
                            "“{}” saved. 1 administrator process can't be limited without administrator rights.",
                            name
                        )
                    } else {
                        tf!(
                            "已保存“{}”。{} 个管理员进程无法由普通权限限制。",
                            "“{}” saved. {} administrator processes can't be limited without administrator rights.",
                            name,
                            access_denied
                        )
                    }
                }
            };
            (msg, Tone::Yellow)
        }
        SaveToastKind::WillApplyOnLaunch => (
            tf!("已保存“{}”。更改将在应用启动时生效。", "“{}” saved. Changes take effect when the app starts.", name),
            Tone::Green,
        ),
    }
}

// ================================================================ choosing an app to add

/// What a click on a row does.
#[derive(Clone, PartialEq)]
enum How { Add(apps::App), Take(String), Planned }

#[derive(Clone, PartialEq)]
struct Pick {
    name: String,
    how: How,
    running: bool,
    icon: String,
}

enum Loaded { Rows(Vec<Pick>), Icon(String, egui::ColorImage) }

struct Picker {
    group: Group,
    query: String,
    /// The row the arrow keys are on.
    sel: usize,
    /// It was moved by a key: bring it into view.
    scroll: bool,
    fresh: bool,
}

/// Some(true): nothing but white in this icon, Some(false): nothing but black.
fn one_shade(img: &egui::ColorImage) -> Option<bool> {
    let seen = || img.pixels.iter().filter(|c| c.a() > 200).map(|c| [c.r(), c.g(), c.b()]);
    let n = seen().count();
    let most = |f: fn([u8; 3]) -> bool| n > 0 && seen().filter(|c| f(*c)).count() * 100 >= n * 97;
    if most(|c| c.iter().all(|x| *x > 225)) { Some(true) } else if most(|c| c.iter().all(|x| *x < 45)) { Some(false) } else { None }
}

/// One row per app: the installed ones, and what Windows starts already although no menu lists it.
fn pick_rows(list: Vec<apps::App>, entries: &[(String, String, Option<String>)], managed: &[ManagedItem]) -> Vec<Pick> {
    let norm = |p: &str| core::procs::normalize(&core::expand_env(p));
    let planned: HashSet<String> = managed.iter().filter(|i| i.target.args.is_empty() || i.origin.is_some()).filter_map(|i| orchestrate::resolve_exe(&i.target)).map(|x| norm(&x)).collect();
    // With arguments, one exe can be many apps.
    let same = |a: &apps::App| managed.iter().any(|i| (&i.target.path, &i.target.args) == (&a.target.path, &a.target.args));
    let mut starts: Vec<(&String, &String, &Option<String>, String)> = entries.iter().map(|(id, name, exe)| (id, name, exe, exe.as_deref().filter(|x| !core::procs::is_generic_host(x)).map(norm).unwrap_or_default())).collect();
    let mut out: Vec<Pick> = vec![];
    for a in list {
        let how = if same(&a) || planned.iter().any(|p| a.is(p)) {
            How::Planned
        } else {
            starts.iter().find(|e| a.is(&e.3)).map_or_else(|| How::Add(a.clone()), |e| How::Take(e.0.clone()))
        };
        starts.retain(|e| !a.is(&e.3));
        out.push(Pick { name: a.name, how, running: a.running, icon: a.icon });
    }
    out.extend(starts.into_iter().map(|(id, name, exe, _)| Pick { name: name.clone(), how: How::Take(id.clone()), running: false, icon: exe.clone().unwrap_or_default() }));
    out.sort_by_cached_key(|p| (p.how == How::Planned, p.name.to_lowercase()));
    out
}

/// The rows to show and how many of them are under "Running". While searching there are no groups.
fn pick_shown<'a>(rows: &'a [Pick], query: &str) -> (Vec<&'a Pick>, usize) {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        let (mut a, b): (Vec<_>, Vec<_>) = rows.iter().partition(|p| p.running && p.how != How::Planned);
        let n = a.len();
        a.extend(b);
        return (a, n);
    }
    let rank = |p: &Pick| {
        let n = p.name.to_lowercase();
        let file = || match &p.how {
            How::Add(a) => a.exe.rsplit('\\').next().unwrap_or_default().to_lowercase(),
            _ => String::new(),
        };
        if n.starts_with(&q) { Some(0) } else if n.split_whitespace().any(|w| w.starts_with(&q)) { Some(1) } else if n.contains(&q) { Some(2) } else if file().contains(&q) { Some(3) } else { None }
    };
    let mut v: Vec<_> = rows.iter().filter_map(|p| Some((p.how == How::Planned, rank(p)?, !p.running, p))).collect();
    v.sort_by_key(|x| (x.0, x.1, x.2));
    (v.into_iter().map(|x| x.3).collect(), 0)
}

impl App {
    fn open_picker(&mut self, ctx: &egui::Context, group: Group) {
        self.picker = Some(Picker { group, query: String::new(), sel: 0, scroll: false, fresh: true });
        let entries: Vec<_> = self.scan.iter().flat_map(|s| &s.entries).filter(|e| e.can_take_over && !e.managed && e.tier != Tier::Windows).map(|e| (e.id.clone(), e.name.clone(), e.exe.clone())).collect();
        let (managed, had) = (self.managed.items.clone(), self.icons.keys().cloned().collect::<HashSet<_>>());
        let (made_up, c) = (self.play.is_some() && core::test_dir().is_none(), ctx.clone());
        let side = (20.0 * ctx.pixels_per_point()).round() as i32;
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            crate::tasks::com_init();
            // Pictures show made-up apps.
            let list = if made_up { core::load_json(&paths::root().join("demo-apps.json")) } else { apps::list() };
            let rows = pick_rows(list, &entries, &managed);
            let _ = tx.send(Loaded::Rows(rows.clone()));
            c.request_repaint();
            let (shown, _) = pick_shown(&rows, "");
            for of in shown.into_iter().map(|p| &p.icon).filter(|i| !i.is_empty() && !had.contains(*i)) {
                if let Some((n, px)) = apps::icon(of, side) {
                    // The window was closed: nobody is waiting any more.
                    if tx.send(Loaded::Icon(of.clone(), egui::ColorImage::from_rgba_premultiplied([n, n], &px))).is_err() {
                        return;
                    }
                    c.request_repaint();
                }
            }
        });
        self.pick_rx = Some(rx);
    }

    fn picker_window(&mut self, ctx: &egui::Context) {
        while let Some(m) = self.pick_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match m {
                Loaded::Rows(r) if self.picks.as_ref() != Some(&r) => self.picks = Some(r),
                Loaded::Rows(_) => {}
                Loaded::Icon(of, img) => {
                    let light = one_shade(&img);
                    self.icons.insert(of.clone(), (ctx.load_texture(of, img, egui::TextureOptions::LINEAR), light));
                }
            }
        }
        let Some(p) = self.picker.as_mut() else { return };
        let group = p.group;
        let (rows, icons) = (self.picks.as_deref(), &self.icons);
        let hit = |k: egui::Key| ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, k));
        let (up, down, enter) = (hit(egui::Key::ArrowUp), hit(egui::Key::ArrowDown), hit(egui::Key::Enter));
        let (mut chosen, mut browse, mut by_hand, mut close) = (None, false, false, false);
        let resp = dialog("picker", ctx, 480.0, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.horizontal(|ui| {
                ui.label(sbt(t("添加应用", "Add app"), 17.0, TEXT()));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| close = icon_button(ui, I_CLOSE, t("关闭 (Esc)", "Close (Esc)")).clicked());
            });
            ui.add_space(12.0);
            let r = field(ui, egui::TextEdit::singleline(&mut p.query).id(Id::new("pick_search")).hint_text(t("搜索应用", "Search apps")).desired_width(f32::INFINITY).min_size(vec2(0.0, 34.0)).vertical_align(Align::Center).margin(Margin { left: 34, right: 10, top: 6, bottom: 6 }));
            ui.painter().text(r.rect.left_center() + vec2(12.0, 0.0), Align2::LEFT_CENTER, I_SEARCH, FontId::new(13.0, crate::ui::icons()), TEXT3());
            if std::mem::take(&mut p.fresh) {
                r.request_focus();
            }
            if r.changed() {
                (p.sel, p.scroll) = (0, true);
            }
            ui.add_space(12.0);
            let h = (ctx.content_rect().height() - 260.0).clamp(120.0, 340.0);
            let (shown, running) = rows.map(|r| pick_shown(r, &p.query)).unwrap_or_default();
            // (Those in the plan already come last and cannot be chosen.)
            let last = shown.iter().filter(|x| x.how != How::Planned).count();
            if up || down {
                p.sel = if down { p.sel + 1 } else { p.sel.saturating_sub(1) };
                p.scroll = true;
            }
            p.sel = p.sel.min(last.saturating_sub(1));
            if enter && last > 0 {
                chosen = Some(shown[p.sel].how.clone());
            }
            if shown.is_empty() {
                ui.allocate_ui_with_layout(vec2(ui.available_width(), h), Layout::top_down(Align::Center), |ui| {
                    ui.set_min_height(h);
                    ui.add_space(h / 2.0 - 36.0);
                    if rows.is_none() {
                        busy_mark(ui);
                        ui.add_space(8.0);
                        ui.label(txt(t("正在加载应用…", "Loading apps…"), 13.0, TEXT3()));
                    } else {
                        ui.label(txt(t("未找到匹配的应用", "No matching apps"), 13.0, TEXT2()));
                        ui.add_space(6.0);
                        ui.label(txt(t("可以浏览应用的文件，或将其拖到此处。", "Browse for the app's file, or drop it here."), 12.0, TEXT3()));
                    }
                });
            } else {
                let scroll = std::mem::take(&mut p.scroll);
                egui::ScrollArea::vertical().id_salt("picks").auto_shrink([false, false]).max_height(h).show(ui, |ui| {
                    let w = ui.available_width() - 12.0;
                    for (i, x) in shown.iter().enumerate() {
                        if p.query.trim().is_empty() && ((i == 0 && running > 0) || i == running) {
                            ui.add_space(if i > 0 { 10.0 } else { 0.0 });
                            let (r, _) = ui.allocate_exact_size(vec2(w, 24.0), Sense::hover());
                            ui.painter().text(r.left_center() + vec2(10.0, 0.0), Align2::LEFT_CENTER, if i < running { t("正在运行", "Running") } else { t("所有应用", "All apps") }, FontId::new(12.0, semibold()), TEXT2());
                        }
                        let off = x.how == How::Planned;
                        let (r, resp) = ui.allocate_exact_size(vec2(w, 40.0), if off { Sense::hover() } else { Sense::CLICK });
                        if scroll && i == p.sel {
                            resp.scroll_to_me(None);
                        }
                        if !ui.is_rect_visible(r) {
                            continue;
                        }
                        let pt = ui.painter();
                        if !off && i == p.sel {
                            pt.rect_filled(r, 6, SELECTED());
                        } else if !off && resp.hovered() {
                            pt.rect_filled(r, 6, if resp.is_pointer_button_down_on() { BTN_HOVER() } else { RAISED() });
                        }
                        if !off && i == p.sel {
                            pt.rect_filled(Rect::from_center_size(egui::pos2(r.left() + 1.5, r.center().y), vec2(3.0, 16.0)), 2, ACCENT());
                        }
                        let at = Rect::from_center_size(egui::pos2(r.left() + 22.0, r.center().y), vec2(20.0, 20.0));
                        match icons.get(&x.icon) {
                            Some((img, light)) => {
                                // White on white, or black on black, as made for a taskbar of the other kind.
                                if *light == Some(!pal::is_dark()) {
                                    pt.rect_filled(at.expand(2.0), 5, if pal::is_dark() { Color32::from_gray(225) } else { Color32::from_gray(70) });
                                }
                                pt.image(img.id(), at, Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), Color32::WHITE.gamma_multiply(if off { 0.45 } else { 1.0 }));
                            }
                            None => {
                                pt.rect_filled(at, 5, RAISED());
                                pt.text(at.center(), Align2::CENTER_CENTER, x.name.chars().next().unwrap_or(' ').to_uppercase().to_string(), FontId::new(11.0, semibold()), TEXT3());
                            }
                        }
                        let tag = match x.how {
                            How::Planned => (t("已在启动计划中", "In startup plan"), TEXT3()),
                            How::Take(_) => (t("登录时启动", "Starts at sign-in"), TEXT2()),
                            How::Add(_) => ("", TEXT3()),
                        };
                        let tag = pt.text(r.right_center() - vec2(10.0, 0.0), Align2::RIGHT_CENTER, tag.0, FontId::new(12.0, FontFamily::Proportional), tag.1);
                        let mut job = egui::text::LayoutJob::simple_singleline(x.name.clone(), FontId::new(13.0, FontFamily::Proportional), if off { TEXT3() } else { TEXT() });
                        job.wrap = egui::text::TextWrapping::truncate_at_width(tag.left() - r.left() - 54.0);
                        let g = pt.layout_job(job);
                        pt.galley(egui::pos2(r.left() + 44.0, r.center().y - g.size().y / 2.0), g, TEXT());
                        if resp.on_hover_cursor(if off { egui::CursorIcon::Default } else { egui::CursorIcon::PointingHand }).clicked() {
                            chosen = Some(x.how.clone());
                        }
                    }
                });
            }
            ui.add_space(12.0);
            let r = ui.available_rect_before_wrap();
            ui.painter().hline(r.x_range(), r.top(), Stroke::new(1.0, BORDER()));
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                browse = button(ui, t("浏览…", "Browse…")).clicked();
                by_hand = ui.add(egui::Button::new(txt(t("手动输入…", "Enter manually…"), 13.0, TEXT2())).frame_when_inactive(false)).clicked();
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| ui.label(txt(t("也可以将文件拖到此处", "Or drop a file here"), 12.0, TEXT3())));
            });
        });
        if browse {
            if let Some(f) = pick_file(t("选择应用", "Choose an app")) {
                self.add_file(ctx, &f, group);
            }
        } else if by_hand {
            self.picker = None;
            let topo = self.topo().clone();
            self.detect = None;
            self.editor = Some(Editor::blank(group, &topo));
        } else if let Some(how) = chosen {
            self.picker = None;
            match how {
                How::Add(a) => self.add_app(ctx, &a, group),
                How::Take(id) => self.take_into(ctx, &id, group),
                How::Planned => {}
            }
        } else if close || resp.should_close() {
            self.picker = None;
        }
    }

    fn take_into(&mut self, ctx: &egui::Context, id: &str, group: Group) {
        self.entry_action(ctx, id, Act::Take);
        if let Some(d) = self.take.as_mut().filter(|_| group != Group::Medium) {
            d.group = group;
        }
    }

    /// A file that was browsed for or dropped: the same as choosing that app in the list.
    fn add_file(&mut self, ctx: &egui::Context, path: &str, group: Group) {
        let Some(a) = apps::from_file(path) else {
            self.toast(ctx, t("无法添加此文件。请选择应用、快捷方式或脚本。", "Couldn't add this file. Choose an app, a shortcut or a script."), Tone::Red, None);
            return;
        };
        self.picker = None;
        let entries: Vec<_> = self.scan.iter().flat_map(|s| &s.entries).filter(|e| e.can_take_over && !e.managed && e.tier != Tier::Windows).map(|e| (e.id.clone(), e.name.clone(), e.exe.clone())).collect();
        let name = a.name.clone();
        match pick_rows(vec![a.clone()], &entries, &self.managed.items).into_iter().find(|p| p.name == name && p.icon == a.icon).map(|p| p.how) {
            Some(How::Take(id)) => self.take_into(ctx, &id, group),
            Some(How::Planned) => self.toast(ctx, tf!("“{}”已在启动计划中。", "“{}” is already in the startup plan.", name), Tone::Info, None),
            _ => self.add_app(ctx, &a, group),
        }
    }

    fn add_app(&mut self, ctx: &egui::Context, a: &apps::App, group: Group) {
        let mut item = a.item();
        item.group = group;
        let (id, name) = (item.id.clone(), item.name.clone());
        let r = ManagedConfig::update(|m| {
            let (before, mut item) = (m.validate(), item.clone());
            item.order = m.next_order(item.group);
            m.items.push(item);
            let errs: Vec<String> = m.validate().into_iter().filter(|e| !before.contains(e)).collect();
            if errs.is_empty() { Ok(()) } else { Err(errs.join("\n")) }
        });
        match r {
            Ok((m, ())) => {
                self.managed = m;
                self.live_for = None;
                self.focus_item = Some(id.clone());
                let op = format!("{UNDO_ADD}{id}");
                self.undo_stack.push(op.clone());
                self.toast(ctx, tf!("已添加“{}”。下次登录时生效。", "“{}” added. Takes effect at next sign-in.", name), Tone::Green, Some(op));
                self.toasts.last_mut().unwrap().edit = Some(id);
            }
            Err(e) => self.toast(ctx, tf!("无法添加“{}”。{}", "Couldn't add “{}”. {}", name, e), Tone::Red, None),
        }
    }

    /// Files dragged onto the startup plan.
    fn dropped(&mut self, ctx: &egui::Context) {
        if self.tab != Tab::Managed || self.editor.is_some() || self.detect.is_some() || self.take.is_some() || self.confirm.is_some() || self.upd_open {
            return;
        }
        let (over, files) = ctx.input(|i| (!i.raw.hovered_files.is_empty(), i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect::<Vec<_>>()));
        for f in files {
            let group = self.picker.as_ref().map_or(Group::Medium, |p| p.group);
            self.add_file(ctx, &f.to_string_lossy(), group);
        }
        if over {
            let p = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, Id::new("drop")));
            let r = ctx.content_rect();
            p.rect_filled(r, 0, POPUP().gamma_multiply(0.92));
            p.rect_stroke(r.shrink(12.0), 10, Stroke::new(1.5, ACCENT()), StrokeKind::Inside);
            p.text(r.center() - vec2(0.0, 12.0), Align2::CENTER_CENTER, t("松开以添加到启动计划", "Drop to add to the startup plan"), FontId::new(15.0, semibold()), TEXT());
            p.text(r.center() + vec2(0.0, 12.0), Align2::CENTER_CENTER, t("应用、快捷方式或脚本", "App, shortcut or script"), FontId::new(12.0, FontFamily::Proportional), TEXT2());
        }
    }
}

/// Everything that can be done with an orchestrated item (⋯ and right click). `at`: position, count in its group.
fn item_menu(ui: &mut egui::Ui, it: &ManagedItem, at: (usize, usize)) -> Option<MAct> {
    let mut out = None;
    ui.set_min_width(170.0);
    let plain = |s: egui::RichText| egui::Button::new(s).frame_when_inactive(false);
    let mut item = |ui: &mut egui::Ui, on: bool, s: &str, col: Color32, a: MAct| {
        if ui.add_enabled(on, plain(txt(s, 13.0, col))).clicked() {
            out = Some(a);
            ui.close();
        }
    };
    item(ui, true, t("编辑…", "Edit…"), TEXT(), MAct::Edit);
    item(ui, true, if it.enabled { t("禁用", "Disable") } else { t("启用", "Enable") }, TEXT(), MAct::Toggle);
    ui.separator();
    if at.1 > 1 {
        item(ui, at.0 > 0, t("上移", "Move up"), TEXT(), MAct::Up);
        item(ui, at.0 + 1 < at.1, t("下移", "Move down"), TEXT(), MAct::Down);
    }
    for g in Group::ALL.into_iter().filter(|g| *g != it.group) {
        item(ui, true, &tf!("移至“{}”", "Move to {}", group_title(g).0), TEXT(), MAct::Group(g));
    }
    ui.separator();
    if it.origin.is_some() {
        item(ui, true, t("还原为由 Windows 启动…", "Restore to Windows…"), DANGER(), MAct::Release);
    } else {
        item(ui, true, t("删除…", "Delete…"), DANGER(), MAct::Release);
    }
    out
}

/// Conditions as text, with starters to click and a plain reading underneath.
fn cond_field(ui: &mut egui::Ui, text: &mut String) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 3.0;
        {
            let rows = text.lines().count().clamp(1, 4);
            let hint = RichText::new(t("无。输入条件，或从下方添加", "None. Type a condition or add one below")).font(FontId::new(12.0, FontFamily::Proportional));
            field(ui, egui::TextEdit::multiline(text).margin(FIELD_IN).desired_rows(rows).desired_width(f32::INFINITY).font(egui::TextStyle::Monospace).hint_text(hint));
            for l in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
                match Condition::parse(l) {
                    Ok(c) => ui.add(egui::Label::new(txt(tf!("含义：{}", "Meaning: {}", cond_say(&c)), 12.0, TEXT3())).wrap()),
                    Err(e) => ui.add(egui::Label::new(txt(e, 12.0, DANGER())).wrap()),
                };
            }
        }
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 14.0;
            for (label, line) in [
                (t("+ 端口", "+ Port"), "tcp 127.0.0.1:7897"),
                (t("+ 网址", "+ URL"), "url https://www.gstatic.com/generate_204 expect=204"),
                (t("+ 进程", "+ Process"), "process name.exe"),
            ] {
                if link(ui, label, ACCENT()).clicked() {
                    if !text.is_empty() && !text.ends_with('\n') {
                        text.push('\n');
                    }
                    text.push_str(line);
                }
            }
        });
    });
}

/// A condition in words.
/// What the log says about an event, for people. The log itself keeps the exact text (Copy log).
fn say_detail(d: &str) -> String {
    if d == "exe" {
        return String::new();
    }
    if let Ok(c) = Condition::parse(d) {
        return cond_say(&c);
    }
    let (c, more) = d.split_once(" — ").unwrap_or((d.trim_end_matches("没有满足"), ""));
    match Condition::parse(c.trim()) {
        Ok(c) => format!("{}{}", tf!("未满足条件“{}”", "Condition not met: {}", cond_say(&c)), if more.is_empty() { String::new() } else { tf!("（{}）", " ({})", more) }),
        Err(_) => d.to_string(),
    }
}

fn cond_say(c: &Condition) -> String {
    use orchestrate::ConditionType as C;
    match c.kind {
        C::Process => tf!("进程 {} 正在运行", "Process {} is running", c.process),
        C::Tcp => tf!("{}:{} 可连接", "{}:{} is reachable", c.host, c.port),
        C::Url => {
            let u = short(c.url.trim_start_matches("https://").trim_start_matches("http://").trim_start_matches("www."), 44);
            if c.proxy.is_empty() { tf!("{} 可访问", "{} is reachable", u) } else { tf!("{} 可通过代理访问", "{} is reachable through the proxy", u) }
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
    /// Why it ended badly, as reported.
    why: String,
    /// It was started (or already ran), so trying again only checks whether it is ready.
    started: bool,
    /// It was already running, so LogonLoom did not start it (it may still have waited for readiness).
    was_running: bool,
}

fn settled(s: ItemState) -> bool {
    s.is_bad() || matches!(s, ItemState::Ready | ItemState::Started | ItemState::AlreadyRunning | ItemState::Disabled | ItemState::Cancelled)
}

/// `now`: for a run that is still going on, how far it is; open stretches reach until then.
fn lanes(r: &RunSummary, now: Option<f64>) -> Vec<Lane> {
    let mut out: Vec<Lane> = vec![];
    let mut evs: Vec<&orchestrate::Event> = r.events.iter().collect();
    evs.sort_by(|a, b| a.offset.partial_cmp(&b.offset).unwrap_or(std::cmp::Ordering::Equal));
    for e in evs {
        let idx = match out.iter().position(|l| l.id == e.item_id) {
            Some(i) => i,
            None => {
                out.push(Lane { id: e.item_id.clone(), name: e.item_name.clone(), segs: vec![], end: e.offset, last: e.state, why: String::new(), started: false, was_running: false });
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
        l.started |= matches!(e.state, ItemState::Started | ItemState::AlreadyRunning | ItemState::WaitingReady);
        if e.state.is_bad() {
            l.why = e.detail.clone();
        }
    }
    if let Some(now) = now {
        for l in out.iter_mut().filter(|l| !settled(l.last)) {
            l.end = l.end.max(now);
            if let Some(s) = l.segs.last_mut() {
                s.1 = l.end;
            }
        }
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

fn fmt_secs(s: f64) -> String {
    if s < 10.0 { format!("{s:.2} s") } else if s < 120.0 { format!("{s:.1} s") } else { format!("{:.0} s", s) }
}

impl App {
    fn timeline(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let arrow = self.arrow(ctx);
        if self.runs.is_empty() {
            let has = !self.managed.items.is_empty();
            let mut go = false;
            page_header(ui, t("启动时间线", "Timeline"), |_| {});
            card().inner_margin(Margin::same(28)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    ui.label(sbt(t("没有启动记录", "No launches yet"), 15.0, TEXT()));
                    ui.label(txt(t("下次登录后，可在此处查看每个应用的启动和就绪时间。", "After your next sign-in, see when each app started and became ready."), 13.0, TEXT3()));
                    ui.add_space(10.0);
                    go = button(ui, if has { t("立即启动", "Start now") } else { t("打开启动计划", "Open startup plan") }).clicked();
                });
            });
            if go && has {
                self.launch(ctx, vec![]);
            } else if go {
                self.tab = Tab::Managed;
            }
            return;
        }
        // Without a choice: the last logon, not whatever was tried by hand since.
        let idx = self.run_sel.as_ref().and_then(|id| self.runs.iter().position(|r| &r.run_id == id)).or_else(|| self.runs.iter().position(|r| r.base_kind == "logon")).unwrap_or(0);
        let r = &self.runs[idx];
        let live = self.active.as_ref().is_some_and(|a| a.0 == r.run_id);
        let now_s = live.then(|| r.base_at.map(|b| (chrono::Local::now() - b).num_milliseconds() as f64 / 1000.0)).flatten();
        let ls = lanes(r, now_s);
        let latest = self.latest();
        // Only what is still wrong and still managed. Something that was started is tried again only when a
        // running copy can be recognised: then it is checked, never started twice.
        let can_retry = |l: &Lane| {
            l.last.is_bad()
                && self.active.is_none()
                && latest.get(&l.id).is_some_and(|x| x.state.is_bad())
                && self.managed.items.iter().any(|i| i.id == l.id && i.enabled && !i.pending)
                && (!l.started || matches!(self.live.get(&l.id), Some(Some(_))))
        };
        let retry: Vec<String> = ls.iter().filter(|l| can_retry(l)).map(|l| l.id.clone()).collect();
        let mut run_ids: Vec<String> = vec![];
        let mut pick: Option<String> = None;
        let label = |r: &RunSummary| format!("{} · {}", r.base_at.map(|b| b.format("%m-%d %H:%M:%S").to_string()).unwrap_or_default(), if r.base_kind == "logon" { t("登录", "Sign-in") } else { t("手动", "Manual") });
        page_header(ui, t("启动时间线", "Timeline"), |ui| {
            feel(ui, Feel::Chevron, |ui| egui::ComboBox::from_id_salt("run").icon(combo_arrow).width(210.0).selected_text(label(r)).show_ui(ui, |ui| {
                for (i, r) in self.runs.iter().enumerate() {
                    let bad = r.last.values().any(|s| s.is_bad());
                    let text = ico_txt(if bad { I_WARN } else { I_CHECK }, &label(r), 13.0, FontFamily::Proportional, if bad { DANGER() } else { TEXT() });
                    if ui.selectable_label(i == idx, text).clicked() {
                        pick = Some(r.run_id.clone());
                    }
                }
            }).response);
            if retry.len() > 1 && button(ui, &tf!("重试 {} 个应用", "Retry {} apps", retry.len())).on_hover_text(t("对于正在运行的应用，仅检查其状态。", "For running apps, only the status is checked.")).clicked() {
                run_ids = retry.clone();
            }
        });
        let mut edit: Option<String> = None;

        // ---- what went wrong comes first, with what to do about it
        let bad: Vec<&Lane> = ls.iter().filter(|l| l.last.is_bad()).collect();
        if !bad.is_empty() {
            // The marks and words are red, not the whole area: the same news is in the result right below.
            card().inner_margin(Margin::symmetric(14, 8)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                for l in bad.iter().take(3) {
                    ui.horizontal(|ui| {
                        let (m, _) = ui.allocate_exact_size(vec2(10.0, 28.0), Sense::hover());
                        paint_mark(ui.painter(), m.center(), Tone::Red, 3.5);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if self.managed.items.iter().any(|i| i.id == l.id) && button(ui, t("编辑", "Edit")).clicked() {
                                edit = Some(l.id.clone());
                            }
                            if can_retry(l) && button(ui, if l.started { t("重新检查", "Check again") } else { t("重试", "Retry") }).on_hover_text(t("如果应用正在运行，则仅检查其状态，不会重复启动。", "If the app is running, only its status is checked. It isn't started twice.")).clicked() {
                                run_ids = vec![l.id.clone()];
                            }
                            let solved = latest.get(&l.id).is_some_and(|x| !x.state.is_bad());
                            let why = if l.started && l.last == ItemState::TimedOut { tf!("已启动，但未在限定时间内就绪：{}", "Started, but didn't become ready in time: {}", say_detail(&l.why)) } else { format!("{}：{}", l.last.label(), say_detail(&l.why)) };
                            let why = if solved { format!("{why}{}", t("（已解决）", " (resolved)")) } else { why };
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.label(sbt(&l.name, 13.0, TEXT()));
                                ui.add(egui::Label::new(txt(&why, 12.0, TEXT2())).truncate()).on_hover_text(&why);
                            });
                        });
                    });
                }
                if bad.len() > 3 {
                    ui.label(txt(tf!("另有 {} 个应用需要注意，请在下方查看。", "{} more apps need attention. See below.", bad.len() - 3), 12.0, TEXT2()));
                }
            });
            ui.add_space(12.0);
        }

        // ---- summary and gantt in one card
        let open = ls.iter().filter(|l| !settled(l.last)).count();
        let total = match (r.base_at, r.finished_at) {
            (Some(b), Some(f)) => (f - b).num_milliseconds() as f64 / 1000.0,
            _ => ls.iter().map(|l| l.end).fold(0.0, f64::max),
        };
        let max_t = ls.iter().map(|l| l.end).fold(0.0, f64::max).max(0.5) * 1.06;
        let step = nice_step(max_t);
        let axis = (max_t / step).ceil() * step;
        let mut sel = self.tl_sel.clone().filter(|id| ls.iter().any(|l| &l.id == id));
        let mut scroll_sel = false;
        if arrow != 0 && !ls.is_empty() {
            let i = match sel.as_ref().and_then(|s| ls.iter().position(|l| &l.id == s)) {
                Some(p) => (p as i32 + arrow).clamp(0, ls.len() as i32 - 1),
                None => 0,
            };
            sel = Some(ls[i as usize].id.clone());
            scroll_sel = true;
        }
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let (band, _) = ui.allocate_exact_size(vec2(ui.available_width(), 54.0), Sense::hover());
            let (v, col) = match () {
                _ if live => (t("正在启动", "In progress").to_string(), ACCENT()),
                _ if !bad.is_empty() => (tf!("{} 个应用需要注意", "{} need attention", bad.len()), DANGER()),
                _ if open > 0 => (t("未完成", "Incomplete").to_string(), WARNING()),
                _ => (t("正常", "No issues").to_string(), SUCCESS()),
            };
            let from = match (r.base_kind.as_str(), r.base_at, r.manager_started_at) {
                ("logon", Some(b), Some(m)) => (t("开始延迟", "Time to begin"), fmt_secs((m - b).num_milliseconds() as f64 / 1000.0)),
                _ => (t("启动方式", "Started by"), t("手动", "Manual").to_string()),
            };
            let cells = [(t("结果", "Result"), v, col), (t("总耗时", "Total"), fmt_secs(total), TEXT()), (t("应用", "Apps"), tf!("{} / {} 已启动", "{} of {} started", ls.iter().filter(|l| l.started).count(), ls.len()), TEXT()), (from.0, from.1, TEXT())];
            let p = ui.painter().clone();
            let cw = band.width() / cells.len() as f32;
            for (i, (k, v, col)) in cells.into_iter().enumerate() {
                let x = band.left() + cw * i as f32;
                if i > 0 {
                    p.vline(x, band.top() + 13.0..=band.bottom() - 13.0, Stroke::new(1.0, BORDER()));
                }
                p.text(egui::pos2(x + 16.0, band.top() + 17.0), Align2::LEFT_CENTER, k, FontId::new(11.0, FontFamily::Proportional), TEXT3());
                p.text(egui::pos2(x + 16.0, band.top() + 36.0), Align2::LEFT_CENTER, v, FontId::new(15.0, semibold()), col);
            }
            p.hline(band.x_range(), band.bottom(), Stroke::new(1.0, BORDER()));
            Frame::new().inner_margin(Margin { left: 12, right: 12, top: 8, bottom: 12 }).show(ui, |ui| {
                let w = ui.available_width();
                let (name_w, res_w) = if w < 660.0 { (124.0, 150.0) } else { (170.0, 176.0) };
                let (ax, _) = ui.allocate_exact_size(vec2(w, 22.0), Sense::hover());
                let x0 = ax.left() + name_w;
                let bw = (w - name_w - res_w).max(80.0);
                let xof = |s: f64| x0 + (s / axis) as f32 * bw;
                // When LogonLoom itself was running: explains the empty stretch before the first launch.
                let hand = match (r.base_kind == "logon", r.base_at, r.manager_started_at) {
                    (true, Some(b), Some(m)) => Some((m - b).num_milliseconds() as f64 / 1000.0).filter(|s| *s > 0.0 && *s < axis),
                    _ => None,
                };
                let mut tk = 0.0;
                while tk <= axis + 1e-9 {
                    // The hand-over label needs the room of a tick next to it.
                    if hand.is_none_or(|h| (xof(h) - xof(tk)).abs() > 34.0) {
                        p.text(egui::pos2(xof(tk), ax.center().y), Align2::CENTER_CENTER, if step < 1.0 { format!("{tk:.1}s") } else { format!("{tk:.0}s") }, FontId::new(11.0, FontFamily::Monospace), TEXT3());
                    }
                    tk += step;
                }
                if let Some(s) = hand {
                    let near = xof(s) - x0 < 26.0;
                    p.text(egui::pos2(if near { x0 } else { xof(s) }, ax.center().y), if near { Align2::LEFT_CENTER } else { Align2::CENTER_CENTER }, t("开始", "Begin"), FontId::new(11.0, semibold()), ACCENT());
                }
                const LANE: f32 = 40.0;
                // Many programs scroll in here, so the events below stay in reach.
                let room = (ui.available_height() * 0.55).max(LANE * 2.0);
                egui::ScrollArea::vertical().id_salt("lanes").max_height(room).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let p = ui.painter().clone();
                    let top = ui.cursor().top();
                    // Grid first, so bars and markers sit on top of it.
                    let bottom = top + LANE * ls.len() as f32;
                    p.vline(x0, top..=bottom, Stroke::new(1.0, BORDER_STRONG()));
                    let mut tk = step;
                    while tk <= axis + 1e-9 {
                        p.vline(xof(tk), top..=bottom, Stroke::new(1.0, BORDER()));
                        tk += step;
                    }
                    for l in &ls {
                        let (rect, resp) = ui.allocate_exact_size(vec2(w, LANE), Sense::click());
                        let is_sel = sel.as_deref() == Some(l.id.as_str());
                        if is_sel && scroll_sel {
                            ui.scroll_to_rect(rect, None);
                        }
                        if !ui.is_rect_visible(rect) {
                            continue;
                        }
                        if is_sel || resp.hovered() {
                            p.rect_filled(rect.shrink2(vec2(0.0, 1.5)), 6, if is_sel { SELECTED() } else { HOVER() });
                        }
                        let cy = rect.center().y;
                        let np = p.with_clip_rect(Rect::from_min_max(rect.min, egui::pos2(x0 - 6.0, rect.bottom())).intersect(p.clip_rect()));
                        np.text(rect.left_center() + vec2(8.0, 0.0), Align2::LEFT_CENTER, short(&l.name, 18), FontId::new(13.0, semibold()), TEXT());
                        p.line_segment([egui::pos2(x0, cy), egui::pos2(x0 + bw, cy)], Stroke::new(1.0, BORDER()));
                        for (a, b, s) in &l.segs {
                            if b <= a {
                                continue;
                            }
                            let col = match s {
                                ItemState::WaitingReady => AMBER(),
                                ItemState::Launching | ItemState::Started => ACCENT(),
                                _ => TEXT3(),
                            };
                            // One point of air between phases.
                            let r = Rect::from_min_max(egui::pos2(xof(*a), cy - 4.0), egui::pos2((xof(*b) - 1.0).max(xof(*a) + 2.0), cy + 4.0));
                            p.rect_filled(r, 4, col);
                        }
                        if settled(l.last) {
                            let c = egui::pos2(xof(l.end) + 6.0, cy);
                            paint_mark(&p, c, state_tone(l.last), 4.5);
                        }
                        let col = match state_tone(l.last) {
                            Tone::Red => DANGER(),
                            Tone::Yellow | Tone::Info => TEXT(),
                            _ => TEXT2(),
                        };
                        p.text(egui::pos2(x0 + bw + 18.0, cy), Align2::LEFT_CENTER, l.last.label(), FontId::new(12.0, FontFamily::Proportional), col);
                        p.text(rect.right_center() - vec2(8.0, 0.0), Align2::RIGHT_CENTER, fmt_secs(l.end), FontId::new(12.0, FontFamily::Monospace), TEXT2());
                        // The phases, only while pointing at the bars: anywhere else it would just cover things.
                        let over_bar = ui.input(|i| i.pointer.hover_pos()).is_some_and(|m| m.x >= x0 && m.x <= x0 + bw);
                        let resp = if over_bar {
                            resp.on_hover_ui(|ui| {
                                for (a, b, s) in l.segs.iter().filter(|x| x.1 > x.0) {
                                    ui.label(RichText::new(format!("{a:.2}–{b:.2}s  {}  ({:.2}s)", s.label(), b - a)).color(TEXT2()));
                                }
                            })
                        } else {
                            resp
                        };
                        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                        if resp.double_clicked() && self.managed.items.iter().any(|i| i.id == l.id) {
                            edit = Some(l.id.clone());
                        } else if resp.clicked() {
                            sel = Some(l.id.clone());
                        }
                    }
                    if let Some(s) = hand {
                        p.vline(xof(s), top - 2.0..=bottom, Stroke::new(1.5, ACCENT()));
                    }
                });
                ui.add_space(8.0);
                // Only the colours and marks that are really there.
                ui.horizontal(|ui| {
                    ui.add_space(name_w);
                    let has = |f: &dyn Fn(ItemState) -> bool| ls.iter().any(|l| l.segs.iter().any(|s| s.1 > s.0 && f(s.2)));
                    let bars = [
                        (TEXT3(), t("等待中", "Waiting"), has(&|s| matches!(s, ItemState::WaitingDelay | ItemState::WaitingDependency | ItemState::WaitingCondition))),
                        (ACCENT(), t("正在启动", "Starting"), has(&|s| matches!(s, ItemState::Launching | ItemState::Started))),
                        (AMBER(), t("等待就绪", "Waiting to be ready"), has(&|s| s == ItemState::WaitingReady)),
                    ];
                    for (c, s, _) in bars.into_iter().filter(|b| b.2) {
                        let (r, _) = ui.allocate_exact_size(vec2(14.0, 8.0), Sense::hover());
                        ui.painter().rect_filled(r, 4, c);
                        ui.label(txt(s, 11.0, TEXT3()));
                        ui.add_space(8.0);
                    }
                    let end = |tone: Tone| ls.iter().any(|l| settled(l.last) && state_tone(l.last) == tone);
                    for (tone, s) in [(Tone::Green, t("已启动或已就绪", "Started or ready")), (Tone::Gray, t("已在运行或已跳过", "Already running or skipped")), (Tone::Red, t("失败", "Failed"))] {
                        if end(tone) {
                            let (r, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
                            paint_mark(ui.painter(), r.center(), tone, 4.0);
                            ui.label(txt(s, 11.0, TEXT3()));
                            ui.add_space(8.0);
                        }
                    }
                });
            });
        });
        let mut copied = false;
        let mut open_item: Option<String> = None;
        ui.add_space(14.0);

        // ---- events
        let title = match sel.as_ref().and_then(|id| ls.iter().find(|l| &l.id == id)) {
            Some(l) => tf!("事件 · {}", "Events · {}", l.name),
            None => t("全部事件", "All events").to_string(),
        };
        let mut all = false;
        ui.horizontal(|ui| {
            ui.set_min_height(28.0);
            ui.label(sbt(&title, 12.0, TEXT2()));
            if sel.is_some() && link(ui, t("全部显示", "Show all"), ACCENT()).on_hover_text("Esc").clicked() {
                all = true;
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 16.0;
                ui.add_space(4.0);
                if link(ui, t("复制日志", "Copy log"), ACCENT()).clicked() {
                    let log: Vec<String> = r.events.iter().filter(|e| sel.as_ref().is_none_or(|s| s == &e.item_id)).map(|e| format!("+{:.2}s  {}  {}  {}", e.offset, e.item_name, e.state.label(), e.detail)).collect();
                    ui.ctx().copy_text(log.join("\n"));
                    copied = true;
                }
                if let Some(id) = sel.as_ref().filter(|s| self.managed.items.iter().any(|i| &i.id == *s)) {
                    if link(ui, t("编辑…", "Edit…"), ACCENT()).clicked() {
                        edit = Some(id.clone());
                    }
                    if link(ui, t("在启动计划中查看", "View in startup plan"), ACCENT()).clicked() {
                        open_item = Some(id.clone());
                    }
                }
            });
        });
        ui.add_space(2.0);
        // Same table as the other pages: every cell centred on its row, long details wrap and grow the row.
        let one = sel.is_some() || ls.len() == 1;
        // "Waiting for another app" is the longest state in English.
        let sw = if core::english() { 188.0 } else { 104.0 };
        let widths: &[f32] = if one { &[74.0, sw, 0.0, 28.0] } else { &[74.0, 132.0, sw, 0.0, 28.0] };
        let k = widths.len() - 3;
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let heads = [t("时间", "Time"), t("应用", "App"), t("状态", "State"), t("详细信息", "Details"), ""];
            let heads: Vec<&str> = heads.into_iter().enumerate().filter(|(i, _)| !(one && *i == 1)).map(|(_, h)| h).collect();
            header_row(ui, widths, &heads);
            egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                // Programs start side by side; the log is in the order things were written down.
                let mut evs: Vec<_> = r.events.iter().filter(|e| sel.as_ref().is_none_or(|s| s == &e.item_id)).collect();
                evs.sort_by(|a, b| a.offset.total_cmp(&b.offset));
                for e in evs {
                    let d = [say_detail(&e.detail), e.pid.map(|p| format!("PID {p}")).unwrap_or_default()].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(" · ");
                    let col = if e.state.is_bad() { DANGER() } else { TEXT2() };
                    let probe = split(Rect::from_min_size(ui.cursor().min, vec2(ui.available_width(), 34.0)), widths);
                    let g = ui.painter().layout(d.clone(), FontId::new(12.0, FontFamily::Proportional), col, probe[k + 1].width());
                    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), (g.size().y + 14.0).max(34.0)), Sense::hover());
                    if !ui.is_rect_visible(rect) {
                        continue;
                    }
                    let c = split(rect, widths);
                    let p = ui.painter();
                    p.hline(egui::Rangef::new(rect.left() + 12.0, rect.right()), rect.bottom() - 0.5, Stroke::new(1.0, BORDER()));
                    p.text(c[0].left_center() + vec2(62.0, 0.0), Align2::RIGHT_CENTER, format!("+{:.2} s", e.offset), FontId::new(12.0, FontFamily::Monospace), TEXT2());
                    if !one {
                        p.text(c[1].left_center(), Align2::LEFT_CENTER, short(&e.item_name, 14), FontId::new(13.0, FontFamily::Proportional), TEXT());
                    }
                    let tone = state_tone(e.state);
                    paint_mark(p, c[k].left_center() + vec2(4.0, 0.0), tone, 3.5);
                    p.text(c[k].left_center() + vec2(14.0, 0.0), Align2::LEFT_CENTER, e.state.label(), FontId::new(12.0, FontFamily::Proportional), col);
                    p.galley(c[k + 1].left_center() - vec2(0.0, g.size().y / 2.0), g, col);
                    if e.state.is_bad() {
                        cell(ui, c[k + 2], |ui| {
                            if icon_button(ui, I_COPY, t("复制", "Copy")).clicked() {
                                ui.ctx().copy_text(d.clone());
                                copied = true;
                            }
                        });
                    }
                }
            });
        });
        self.tl_sel = if all { None } else { sel };
        if let Some(id) = pick {
            self.run_sel = Some(id);
            self.tl_sel = None;
        }
        if !run_ids.is_empty() {
            self.launch(ctx, run_ids);
        }
        if let Some(id) = edit {
            self.open_editor(&id);
        }
        if let Some(id) = open_item {
            self.focus_item = Some(id);
            self.tab = Tab::Managed;
        }
        if copied {
            self.toast(ctx, t("已复制", "Copied"), Tone::Green, None);
        }
    }
}

// ================================================================ history

impl App {
    fn history_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut only = self.hist_undoable;
        let undoable = |r: &changes::Record| r.status == Status::Completed && matches!(r.action, Action::Disable | Action::Enable | Action::AutoReclaim);
        let n_undo = self.history.iter().filter(|r| undoable(r)).count();
        page_header(ui, t("更改历史记录", "Change history"), |ui| {
            let items = [(tf!("全部 {}", "All {}", self.history.len()), None), (tf!("可撤销 {}", "Can undo {}", n_undo), None)];
            if let Some(i) = segmented(ui, &items, only as usize) {
                only = i == 1;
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
                        ui.label(sbt(t("没有可撤销的更改", "Nothing to undo"), 15.0, TEXT()));
                        ui.add_space(8.0);
                        if button(ui, t("全部显示", "Show all")).clicked() {
                            self.hist_undoable = false;
                        }
                        return;
                    }
                    ui.label(sbt(t("没有更改历史记录", "No changes yet"), 15.0, TEXT()));
                    ui.label(txt(t("对启动应用所做的更改将显示在此处。", "Changes you make to startup apps appear here."), 13.0, TEXT3()));
                });
            });
            return;
        }
        let mut undo: Option<String> = None;
        let mut open = self.hist_open.clone();
        let mut copied = false;
        let mut go: Option<String> = None;
        let narrow = ui.available_width() < 730.0;
        let widths = if narrow { [112.0, 0.0, 84.0, 64.0, 70.0, 56.0] } else { [122.0, 0.0, 96.0, 190.0, 80.0, 60.0] };
        card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            header_row(ui, &widths, &[t("时间", "Time"), t("应用", "App"), t("操作", "Action"), t("更改", "Change"), t("结果", "Result"), ""]);
            egui::ScrollArea::vertical().auto_shrink([false, true]).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for r in list {
                    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 38.0), Sense::click());
                    let is_open = open.as_deref() == Some(r.op_id.as_str());
                    if !ui.is_rect_visible(rect) && !is_open {
                        continue;
                    }
                    ui.painter().hline(egui::Rangef::new(rect.left() + 30.0, rect.right()), rect.bottom() - 0.5, Stroke::new(1.0, BORDER()));
                    if is_open || ui.rect_contains_pointer(rect) {
                        ui.painter().rect_filled(rect.shrink2(vec2(5.0, 1.5)), 6, if is_open { SELECTED() } else { HOVER() });
                    }
                    let faded = r.status == Status::Undone;
                    let c = split(rect, &widths);
                    ui.painter().text(c[0].left_center(), Align2::LEFT_CENTER, if is_open { I_CHEV_D } else { I_CHEV_R }, FontId::new(10.0, icons()), TEXT3());
                    ui.painter().text(c[0].left_center() + vec2(18.0, 0.0), Align2::LEFT_CENTER, r.at.format("%m-%d %H:%M"), FontId::new(12.0, FontFamily::Monospace), TEXT2());
                    cell(ui, c[1], |ui| {
                        ui.add(egui::Label::new(txt(&r.entry_name, 13.0, if faded { TEXT3() } else { TEXT() })).truncate());
                        ui.add(egui::Label::new(txt(format!("· {}", r.source), 11.0, TEXT3())).truncate());
                    });
                    cell(ui, c[2], |ui| {
                        let (s, col) = match r.action {
                            Action::Disable => (t("禁用", "Disable"), TEXT2()),
                            Action::Enable => (t("启用", "Enable"), TEXT2()),
                            Action::TakeOver => (t("添加到启动计划", "Add to plan"), TEXT2()),
                            Action::Release => (t("还原", "Restore"), TEXT2()),
                            Action::AutoReclaim => (t("自动禁用", "Auto-disable"), WARNING()),
                            Action::Undo => (t("撤销", "Undo"), TEXT2()),
                        };
                        ui.label(txt(s, 12.0, if faded { TEXT3() } else { col }));
                    });
                    cell(ui, c[3], |ui| {
                        let st = |s: &changes::Switch| if s.service.is_some() { s.describe() } else if s.is_enabled() { t("开", "On").into() } else { t("关", "Off").into() };
                        // Who starts it, for a move: "On → Off" would read as if it no longer started.
                        let what = match r.action {
                            Action::TakeOver if !narrow => t("Windows → 启动计划", "Windows → Startup plan").to_string(),
                            Action::Release if !narrow => t("启动计划 → Windows", "Startup plan → Windows").to_string(),
                            _ => format!("{} → {}", st(&r.before), st(&r.after)),
                        };
                        ui.label(txt(what, 13.0, if faded { TEXT3() } else { TEXT2() }));
                    });
                    cell(ui, c[4], |ui| {
                        let (s, tone) = match r.status {
                            Status::Completed => (t("已完成", "Done"), Tone::Green),
                            Status::Pending => (t("未完成", "Pending"), Tone::Yellow),
                            Status::Failed => (t("失败", "Failed"), Tone::Red),
                            Status::Cancelled => (t("已取消", "Canceled"), Tone::Gray),
                            Status::Undone => (t("已撤销", "Undone"), Tone::Gray),
                            Status::Conflict => (t("冲突", "Conflict"), Tone::Red),
                        };
                        let resp = status(ui, s, tone);
                        if !r.error.is_empty() {
                            resp.on_hover_text(&r.error);
                        }
                    });
                    cell(ui, c[5], |ui| {
                        if undoable(r) && link(ui, t("撤销", "Undo"), ACCENT()).clicked() {
                            undo = Some(r.op_id.clone());
                        }
                        // A take-over is not undone here but released over there.
                        if let Some(id) = r.managed_item.as_ref().filter(|id| r.action == Action::TakeOver && self.managed.items.iter().any(|i| &i.id == *id)) {
                            if link(ui, t("查看", "View"), ACCENT()).on_hover_text(t("可在启动计划中还原。", "You can restore it in the startup plan.")).clicked() {
                                go = Some(id.clone());
                            }
                        }
                    });
                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        open = if is_open { None } else { Some(r.op_id.clone()) };
                    }
                    if is_open {
                        Frame::new().inner_margin(Margin { left: 30, right: 16, top: 8, bottom: 10 }).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 4.0;
                            let d = format!("{}\n{}\n→ {}", r.entry_id, r.before.describe(), r.after.describe());
                            ui.add(egui::Label::new(RichText::new(&d).monospace().color(TEXT2())).wrap().selectable(true));
                            for (s, c) in [(&r.note, TEXT3()), (&r.error, DANGER())] {
                                if !s.is_empty() {
                                    ui.add(egui::Label::new(txt(s, 12.0, c)).wrap().selectable(true));
                                }
                            }
                            if link(ui, t("复制详细信息", "Copy details"), ACCENT()).clicked() {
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
            self.undo(ctx, op);
        }
    }
}

// ================================================================ settings

// ================================================================ my scripts

#[derive(Clone, Copy, PartialEq)]
enum SAct { Run, Edit, Log, Folder, Goto, Remove }

struct ScriptEd {
    s: Script,
    orig: Script,
    is_new: bool,
    errors: Vec<String>,
    leaving: bool,
}

fn script_tone(s: State) -> Tone {
    match s {
        State::Ok | State::Up => Tone::Green,
        State::Running => Tone::Info,
        State::Stale | State::Off => Tone::Yellow,
        State::Stopped | State::Failed | State::Gone => Tone::Red,
        State::Unknown | State::Never => Tone::Gray,
    }
}

/// "14:32", "yesterday 14:32", "12-18 14:32".
fn day_time(d: chrono::DateTime<chrono::Local>) -> String {
    match (chrono::Local::now().date_naive() - d.date_naive()).num_days() {
        0 => tf!("今天 {}", "today {}", d.format("%H:%M")),
        1 => tf!("昨天 {}", "yesterday {}", d.format("%H:%M")),
        _ => d.format("%m-%d %H:%M").to_string(),
    }
}

fn show_in_folder(p: &str) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", core::expand_env(p))).spawn();
}

/// Open a log in the editor the user has chosen for it, else Notepad.
fn open_file(p: &str) {
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    // A log that ends in .ps1 or the like must not be run.
    let p = core::expand_env(p);
    let text = ["log", "txt", "jsonl", "json", "csv", "md"].iter().any(|e| p.to_lowercase().ends_with(&format!(".{e}")));
    let w = core::wide(&p);
    let ok = text && unsafe { ShellExecuteW(None, windows::core::w!("open"), windows::core::PCWSTR(w.as_ptr()), None, None, SW_SHOWNORMAL) }.0 as usize > 32;
    if !ok {
        let _ = std::process::Command::new(core::system_dir().join("notepad.exe")).arg(&p).spawn();
    }
}

/// Windows' own "Open" dialog. None = cancelled.
fn pick_file(title: &str) -> Option<String> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::{FileOpenDialog, IFileOpenDialog, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, SIGDN_FILESYSPATH};
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let _ = d.SetOptions(FOS_FILEMUSTEXIST | FOS_FORCEFILESYSTEM);
        let w = core::wide(title);
        let _ = d.SetTitle(windows::core::PCWSTR(w.as_ptr()));
        let h = WINDOW.load(std::sync::atomic::Ordering::Relaxed);
        d.Show((h != 0).then_some(HWND(h as _))).ok()?;
        let p = d.GetResult().ok()?.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as _));
        s
    }
}

impl App {
    /// Look at all scripts off the UI thread.
    fn check_scripts(&mut self, ctx: &egui::Context) {
        self.scripts = scripts::Config::load().scripts;
        self.looked_at = ctx.input(|i| i.time);
        if self.scripts_rx.is_some() {
            return;
        }
        // Pictures and played scripts show made-up ones.
        if self.play.is_some() && core::test_dir().is_none() {
            self.reports = core::load_json(&paths::root().join("demo-reports.json"));
            return;
        }
        let (list, c) = (self.scripts.clone(), ctx.clone());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            crate::tasks::com_init();
            let notes = scripts::Notes::load();
            let _ = tx.send(list.iter().map(|s| (s.id.clone(), scripts::look(s, &notes))).collect());
            c.request_repaint();
        });
        self.scripts_rx = Some(rx);
    }

    fn bad_scripts(&self) -> Vec<State> {
        self.scripts.iter().filter_map(|s| self.reports.get(&s.id)).map(|r| r.state).filter(|s| s.is_bad()).collect()
    }

    fn scripts_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        // While somebody looks, the page keeps itself up to date.
        let now = ctx.input(|i| i.time);
        if self.focused && now - self.looked_at > 10.0 {
            self.check_scripts(ctx);
        }
        ctx.request_repaint_after(std::time::Duration::from_secs(10));
        let (mut add, mut custom): (Option<String>, bool) = (None, false);
        let have: HashSet<String> = self.scripts.iter().map(|s| s.task.to_lowercase()).collect();
        // Those that run a script first: they are what this page is for.
        let mut tasks: Vec<(&str, &str, bool)> = self.scan.iter().flat_map(|s| &s.entries).filter(|e| e.kind == SourceKind::Task && e.tier != Tier::Windows && e.id != crate::inventory::SELF_TASK_ID && !have.contains(&e.location.to_lowercase())).map(|e| (e.location.as_str(), e.name.as_str(), scripts::looks_like_script(&e.raw_command))).collect();
        tasks.sort_by_key(|x| (!x.2, x.1.to_lowercase()));
        page_header(ui, t("我的脚本", "My scripts"), |ui| {
            menu_button(ui, Feel::Chevron, opens(ico_txt(I_ADD, t("添加", "Add"), 13.0, FontFamily::Proportional, TEXT())), |ui| {
                ui.set_min_width(300.0);
                egui::ScrollArea::vertical().max_height(340.0).show(ui, |ui| {
                    for (script, title) in [(true, t("运行脚本的计划任务", "Scheduled tasks that run a script")), (false, t("其他计划任务", "Other scheduled tasks"))] {
                        let list: Vec<_> = tasks.iter().filter(|x| x.2 == script).collect();
                        if list.is_empty() {
                            continue;
                        }
                        ui.label(txt(title, 12.0, TEXT3()));
                        for (path, name, _) in list {
                            let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width().max(280.0), 28.0), Sense::click());
                            if resp.hovered() || resp.has_focus() {
                                ui.painter().rect_filled(r, 6, HOVER());
                            }
                            ui.painter().text(r.left_center() + vec2(8.0, 0.0), Align2::LEFT_CENTER, short(crate::tasks::short_name(name), 36), FontId::new(13.0, FontFamily::Proportional), TEXT());
                            if resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(*path).clicked() {
                                add = Some((*path).to_string());
                                ui.close();
                            }
                        }
                        ui.add_space(6.0);
                    }
                    if tasks.is_empty() {
                        ui.label(txt(t("没有可添加的计划任务", "No scheduled tasks to add"), 12.0, TEXT3()));
                    }
                });
                ui.separator();
                if ui.add(egui::Button::new(t("脚本或日志文件…", "Script or log file…")).frame_when_inactive(false)).clicked() {
                    custom = true;
                    ui.close();
                }
            });
        });
        if custom {
            self.script_ed = Some(ScriptEd { s: Script::default(), orig: Script::default(), is_new: true, errors: vec![], leaving: false });
        }
        if let Some(path) = add {
            self.add_script(ctx, path);
        }
        if self.scripts.is_empty() {
            ui.add_space(ui.available_height() * 0.28);
            ui.vertical_centered(|ui| {
                ui.label(sbt(t("在一处查看你的脚本", "See your scripts in one place"), 15.0, TEXT()));
                ui.add_space(4.0);
                ui.label(txt(t("添加由计划任务或其他方式运行的脚本。当脚本丢失、停止、失败或长时间未成功运行时，LogonLoom 会通知你。", "Add scripts that run from a scheduled task or any other way. LogonLoom notifies you when one goes missing, stops, fails or hasn't succeeded for a long time."), 13.0, TEXT2()));
            });
            return;
        }
        let mut act: Option<(String, SAct)> = None;
        // Trouble first, then by name.
        let mut order: Vec<&Script> = self.scripts.iter().collect();
        order.sort_by_key(|s| (!self.reports.get(&s.id).is_some_and(|r| r.state.is_bad()), s.name.to_lowercase()));
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            card().show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for (k, s) in order.into_iter().enumerate() {
                    if k > 0 {
                        let r = ui.available_rect_before_wrap();
                        ui.painter().hline(egui::Rangef::new(r.left() + 16.0, r.right()), r.top(), Stroke::new(1.0, BORDER()));
                    }
                    let r = self.reports.get(&s.id);
                    // The row itself senses clicks, underneath its buttons.
                    let shown = ui.scope_builder(UiBuilder::new().id_salt(&s.id).sense(Sense::click()), |ui| {
                        if ui.response().hovered() || ui.rect_contains_pointer(ui.response().rect) {
                            ui.painter().rect_filled(ui.response().rect.shrink(4.0), 6, HOVER());
                        }
                        Frame::new().inner_margin(Margin { left: 16, right: 10, top: 10, bottom: 12 }).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            script_row(ui, s, r, &mut act);
                        });
                    })
                    .response;
                    shown.context_menu(|ui| {
                        if let Some(a) = script_menu(ui, s, r) {
                            act = Some((s.id.clone(), a));
                        }
                    });
                    if shown.double_clicked() {
                        act = Some((s.id.clone(), SAct::Edit));
                    }
                }
            });
        });
        if let Some((id, a)) = act {
            self.script_action(ctx, &id, a);
        }
    }

    fn add_script(&mut self, ctx: &egui::Context, path: String) {
        if self.play.is_some() && core::test_dir().is_none() {
            let s = Script { name: path.trim_start_matches('\\').into(), task: path, max_age_minutes: 60, ..Default::default() };
            self.script_ed = Some(ScriptEd { orig: s.clone(), s, is_new: true, errors: vec![], leaving: false });
            return;
        }
        self.work(ctx, t("正在读取计划任务…", "Reading the scheduled task…").into(), false, move || crate::tasks::look_up(&path), |a, ctx, r| match r {
            Ok(Some(ti)) => {
                let s = scripts::from_task(&ti);
                a.script_ed = Some(ScriptEd { orig: s.clone(), s, is_new: true, errors: vec![], leaving: false });
            }
            Ok(None) => a.after_change(ctx, t("此计划任务已不存在。", "This scheduled task doesn't exist any more.").into(), Tone::Red, None),
            Err(e) => a.toast(ctx, tf!("无法读取计划任务。{}", "Couldn't read the scheduled task. {}", e), Tone::Red, None),
        });
    }

    fn script_action(&mut self, ctx: &egui::Context, id: &str, a: SAct) {
        let Some(s) = self.scripts.iter().find(|s| s.id == id).cloned() else { return };
        let acts = self.acts();
        match a {
            SAct::Edit => self.script_ed = Some(ScriptEd { orig: s.clone(), s, is_new: false, errors: vec![], leaving: false }),
            SAct::Goto => {
                self.filter.clear();
                self.inv_filter = InvFilter::All;
                self.hide_services = false;
                self.selected = self.scan.as_ref().and_then(|x| x.entries.iter().find(|e| e.kind == SourceKind::Task && e.location.eq_ignore_ascii_case(&s.task))).map(|e| e.id.clone());
                self.scroll_sel = true;
                self.tab = Tab::Inventory;
            }
            SAct::Remove => {
                let r = scripts::Config::update(|c| c.scripts.retain(|x| x.id != s.id));
                let ok = r.is_ok();
                self.scripts_saved(ctx, r);
                if ok {
                    self.removed = Some(s.clone());
                    self.undo_stack.retain(|x| x != UNDO_SCRIPT);
                    self.undo_stack.push(UNDO_SCRIPT.into());
                    self.toast(ctx, tf!("已移除“{}”。脚本本身没有更改。", "“{}” was removed. The script itself wasn't changed.", s.name), Tone::Green, Some(UNDO_SCRIPT.into()));
                }
            }
            _ if !acts => {}
            SAct::Log => open_file(&s.log),
            SAct::Folder => {
                if let Some(f) = self.reports.get(id).map(|r| r.file.clone()).filter(|f| !f.is_empty()) {
                    show_in_folder(&f);
                }
            }
            SAct::Run => {
                let name = s.name.clone();
                self.work(ctx, t("正在运行脚本…", "Running the script…").into(), true, move || crate::tasks::run_safely(&s.task), move |a, ctx, r| {
                    match r {
                        Ok(()) => a.toast(ctx, tf!("已开始运行“{}”。", "“{}” is running.", name), Tone::Green, None),
                        Err(e) => a.toast(ctx, e, Tone::Red, None),
                    }
                    a.check_scripts(ctx);
                });
            }
        }
    }

    fn scripts_saved(&mut self, ctx: &egui::Context, r: Result<scripts::Config, String>) {
        if let Err(e) = r {
            self.toast(ctx, tf!("无法保存更改。{}", "Couldn't save changes. {}", e), Tone::Red, None);
        }
        // A look that is still going on is about the old list.
        self.scripts_rx = None;
        self.check_scripts(ctx);
    }

    fn script_window(&mut self, ctx: &egui::Context) {
        let Some(ed) = self.script_ed.as_mut() else { return };
        let mut save = ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::S) || i.consume_key(egui::Modifiers::COMMAND, egui::Key::Enter));
        let (mut cancel, mut pick) = (false, None);
        // An id for each form: a dialog keeps the height it had.
        let resp = dialog(if ed.s.task.is_empty() { "script-file" } else { "script-task" }, ctx, 600.0, |ui| {
            ui.label(sbt(if ed.is_new { t("添加脚本", "Add script").to_string() } else { tf!("编辑“{}”", "Edit “{}”", ed.orig.name) }, 17.0, TEXT()));
            ui.add_space(8.0);
            const LW: f32 = 104.0;
            let path_row = |ui: &mut egui::Ui, label: &str, v: &mut String, hint: &str, what: bool, pick: &mut Option<bool>| {
                form_row(ui, LW, label, |ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if button(ui, t("浏览…", "Browse…")).clicked() {
                            *pick = Some(what);
                        }
                        field(ui, egui::TextEdit::singleline(v).hint_text(hint).margin(FIELD_IN).desired_width(f32::INFINITY).font(egui::TextStyle::Monospace));
                    });
                });
            };
            let task = !ed.s.task.is_empty();
            form_row(ui, LW, t("名称", "Name"), |ui| {
                field(ui, egui::TextEdit::singleline(&mut ed.s.name).margin(FIELD_IN).desired_width(f32::INFINITY));
            });
            if task {
                form_row(ui, LW, t("计划任务", "Scheduled task"), |ui| {
                    ui.add(egui::Label::new(txt(&ed.s.task, 13.0, TEXT())).truncate());
                });
            } else {
                path_row(ui, t("脚本文件", "Script file"), &mut ed.s.file, t("可选", "Optional"), true, &mut pick);
            }
            path_row(ui, t("日志文件", "Log file"), &mut ed.s.log, if task { t("可选", "Optional") } else { t("用于判断脚本是否成功运行", "Tells whether the script succeeded") }, false, &mut pick);
            if !ed.s.log.trim().is_empty() {
                form_row(ui, LW, t("错误字样", "Error words"), |ui| {
                    field(ui, egui::TextEdit::singleline(&mut ed.s.words).margin(FIELD_IN).desired_width(f32::INFINITY)).on_hover_text(t("日志最后一行包含其中任一字样时视为失败。用逗号分隔。", "The script counts as failed when the last line of the log has one of these. Separate with commas."));
                });
            }
            form_row(ui, LW, t("时限", "Overdue after"), |ui| {
                let s = &mut ed.s;
                feel(ui, Feel::Chevron, |ui| egui::ComboBox::from_id_salt("age").icon(combo_arrow).width(140.0).selected_text(scripts::age_text(s.max_age_minutes)).show_ui(ui, |ui| {
                    for a in scripts::AGES {
                        ui.selectable_value(&mut s.max_age_minutes, a, scripts::age_text(a));
                    }
                }).response);
                ui.label(txt(t("超过此时间没有成功运行时视为有问题", "without a successful run"), 12.0, TEXT3()));
            });
            if task {
                form_row(ui, LW, t("运行方式", "Runs"), |ui| {
                    ed.s.resident ^= check(ui, t("应保持运行，停止时视为有问题", "All the time. Stopping counts as a problem"), ed.s.resident).clicked();
                });
            }
            form_row(ui, LW, t("通知", "Notifications"), |ui| {
                ed.s.notify ^= check(ui, t("脚本丢失、停止、失败或超过时限时通知我", "Notify me when it goes missing, stops, fails or is overdue"), ed.s.notify).clicked();
            });
            for e in &ed.errors {
                ui.add_space(4.0);
                ui.add(egui::Label::new(txt(e, 12.0, DANGER())).wrap());
            }
            ui.add_space(16.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if primary_button(ui, if ed.is_new { t("添加", "Add") } else { t("保存", "Save") }).on_hover_text("Ctrl+S").clicked() {
                    save = true;
                }
                if button(ui, if ed.leaving { t("放弃更改", "Discard changes") } else { t("取消", "Cancel") }).clicked() {
                    cancel = true;
                }
                if ed.leaving {
                    ui.label(txt(t("有未保存的更改", "You have unsaved changes"), 12.0, WARNING()));
                }
            });
        });
        if save {
            self.save_script(ctx);
        } else if cancel {
            self.script_ed = None;
        } else if resp.should_close() {
            if ed.s != ed.orig {
                ed.leaving = true;
            } else {
                self.script_ed = None;
            }
        }
        if let Some(script) = pick.filter(|_| self.acts()) {
            let title = if script { t("选择脚本文件", "Choose a script file") } else { t("选择日志文件", "Choose a log file") };
            // Its own thread: the dialog wants an apartment of its own.
            let pick = move || std::thread::spawn(move || pick_file(title)).join().ok().flatten();
            self.work(ctx, t("正在选择文件…", "Choosing a file…").into(), false, pick, move |a, _, p| {
                if let (Some(ed), Some(p)) = (a.script_ed.as_mut(), p) {
                    if script {
                        if ed.s.name.trim().is_empty() {
                            ed.s.name = std::path::Path::new(&p).file_stem().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
                        }
                        ed.s.file = p;
                    } else {
                        ed.s.log = p;
                    }
                }
            });
        }
    }

    fn save_script(&mut self, ctx: &egui::Context) {
        let Some(ed) = self.script_ed.as_mut() else { return };
        let mut s = ed.s.clone();
        for v in [&mut s.name, &mut s.file, &mut s.log] {
            *v = v.trim().trim_matches('"').trim().to_string();
        }
        ed.errors.clear();
        if s.name.is_empty() {
            ed.errors.push(t("请输入名称。", "Enter a name.").into());
        }
        if s.task.is_empty() && s.file.is_empty() && s.log.is_empty() {
            ed.errors.push(t("请指定脚本文件或日志文件。", "Choose a script file or a log file.").into());
        }
        if s.task.is_empty() && s.log.is_empty() && s.max_age_minutes > 0 {
            ed.errors.push(t("需要日志文件才能判断上次成功运行的时间。", "A log file is needed to tell when the script last succeeded.").into());
        }
        // What was never there cannot go missing. (Unchanged paths may well be gone: that is what the row says.)
        for (p, was) in [(&s.file, &ed.orig.file), (&s.log, &ed.orig.log)] {
            if !p.is_empty() && (ed.is_new || p != was) && scripts::there(p) != Some(true) {
                ed.errors.push(tf!("找不到文件：{}", "File not found: {}", p));
            }
        }
        if !ed.errors.is_empty() {
            return;
        }
        if s.id.is_empty() {
            s.id = core::new_id();
        }
        s.added.get_or_insert_with(chrono::Local::now);
        self.put_script(ctx, s);
        self.script_ed = None;
    }

    /// Add it, or replace the one with its id.
    fn put_script(&mut self, ctx: &egui::Context, s: Script) {
        let r = scripts::Config::update(|c| match c.scripts.iter_mut().find(|x| x.id == s.id) {
            Some(x) => *x = s,
            None => c.scripts.push(s),
        });
        self.scripts_saved(ctx, r);
    }
}

fn script_row(ui: &mut egui::Ui, s: &Script, r: Option<&Report>, act: &mut Option<(String, SAct)>) {
    let mut hit = |a: SAct| *act = Some((s.id.clone(), a));
    ui.spacing_mut().item_spacing.y = 3.0;
    ui.horizontal(|ui| {
        ui.set_min_height(28.0);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            more_menu(ui, TEXT2(), |ui| {
                if let Some(a) = script_menu(ui, s, r) {
                    hit(a);
                }
            });
            if button(ui, t("编辑", "Edit")).clicked() {
                hit(SAct::Edit);
            }
            if !s.log.is_empty() && button(ui, t("查看日志", "View log")).clicked() {
                hit(SAct::Log);
            }
            if !s.task.is_empty() {
                ui.add_enabled_ui(can_run(r), |ui| {
                    if icon_button(ui, I_PLAY, t("立即运行", "Run now")).clicked() {
                        hit(SAct::Run);
                    }
                });
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.add(egui::Label::new(sbt(&s.name, 14.0, TEXT())).truncate());
                if let Some(r) = r {
                    ui.add_space(4.0);
                    status(ui, r.state.label(), script_tone(r.state));
                }
            });
        });
    });
    let Some(r) = r else { return };
    for l in r.detail.lines() {
        ui.add(egui::Label::new(txt(l, 12.0, match script_tone(r.state) {
            Tone::Red => DANGER(),
            Tone::Yellow => WARNING(),
            _ => TEXT2(),
        })).truncate()).on_hover_text(l);
    }
    let mut parts = vec![];
    if !s.task.is_empty() {
        parts.push(if r.when.is_empty() { t("计划任务", "Scheduled task").to_string() } else { tf!("计划任务：{}", "Scheduled task: {}", r.when) });
    }
    if let Some(d) = r.last_ok.filter(|_| r.state != State::Up) {
        parts.push(tf!("上次成功：{}", "Last success: {}", day_time(d)));
    }
    if s.resident && !s.task.is_empty() {
        parts.push(t("应保持运行", "Meant to keep running").into());
    }
    if s.max_age_minutes > 0 {
        parts.push(tf!("时限：{}", "Overdue after {}", scripts::age_text(s.max_age_minutes)));
    }
    if !s.notify {
        parts.push(t("不通知", "No notifications").into());
    }
    ui.add(egui::Label::new(txt(parts.join(" · "), 12.0, TEXT3())).truncate());
}

fn can_run(r: Option<&Report>) -> bool {
    r.is_some_and(|r| !r.running && !matches!(r.state, State::Off | State::Gone | State::Unknown))
}

fn script_menu(ui: &mut egui::Ui, s: &Script, r: Option<&Report>) -> Option<SAct> {
    let mut out = None;
    let mut item = |ui: &mut egui::Ui, on: bool, text: &str, a: SAct| {
        if ui.add_enabled(on, egui::Button::new(text).frame_when_inactive(false)).clicked() {
            out = Some(a);
            ui.close();
        }
    };
    ui.set_min_width(190.0);
    if !s.task.is_empty() {
        item(ui, can_run(r), t("立即运行", "Run now"), SAct::Run);
    }
    item(ui, true, t("编辑…", "Edit…"), SAct::Edit);
    ui.separator();
    item(ui, !s.log.is_empty(), t("查看日志", "View log"), SAct::Log);
    item(ui, r.is_some_and(|r| !r.file.is_empty()), t("打开文件位置", "Open file location"), SAct::Folder);
    if !s.task.is_empty() {
        item(ui, true, t("在“启动应用”中查看", "View in Startup apps"), SAct::Goto);
    }
    ui.separator();
    item(ui, true, t("从列表中移除", "Remove from list"), SAct::Remove);
    out
}

fn setting_row(ui: &mut egui::Ui, title: &str, desc: &str, right: impl FnOnce(&mut egui::Ui)) {
    let mono = desc.get(1..3) == Some(":\\");
    Frame::new().inner_margin(Margin::symmetric(16, 12)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.set_max_width((ui.available_width() - if mono { 120.0 } else { 72.0 }).max(160.0));
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(txt(title, 13.0, TEXT()));
                if !desc.is_empty() {
                    let d = if mono { RichText::new(desc).monospace().color(TEXT3()) } else { txt(desc, 12.0, TEXT3()) };
                    ui.add(egui::Label::new(d).wrap());
                }
            });
            ui.with_layout(Layout::right_to_left(Align::Center), right);
        });
    });
}

/// Is the build on disk newer than the running tray or this window?
fn outdated() -> bool {
    core::build_id() != core::disk_build_id() || crate::tray::is_outdated()
}

fn fmt_mb(b: u64) -> String {
    format!("{:.1} MB", b as f64 / 1_048_576.0)
}

/// The little Markdown that release notes use: headings and lists.
fn release_notes(ui: &mut egui::Ui, notes: &str) {
    ui.spacing_mut().item_spacing.y = 5.0;
    for l in notes.lines().map(|l| l.trim().replace("**", "").replace('`', "")).filter(|l| !l.is_empty()) {
        if l.starts_with('#') {
            ui.add_space(4.0);
            ui.label(sbt(l.trim_start_matches('#').trim(), 13.0, TEXT()));
        } else if let Some(x) = l.strip_prefix("- ").or(l.strip_prefix("* ")) {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.label(txt("•", 13.0, TEXT3()));
                ui.add(egui::Label::new(txt(x, 13.0, TEXT2())).wrap());
            });
        } else {
            ui.add(egui::Label::new(txt(&l, 13.0, TEXT2())).wrap());
        }
    }
}

fn divider(ui: &mut egui::Ui) {
    let r = ui.available_rect_before_wrap();
    ui.painter().hline(r.x_range().shrink(16.0), r.top(), Stroke::new(1.0, BORDER()));
}

impl App {
    fn settings(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        page_header(ui, t("设置", "Settings"), |_| {});
        let mut task_toggle: Option<bool> = None;
        let mut repair = false;
        let mut lang_changed = false;
        let mut notify_changed = false;
        let mut copied = false;
        let (mut upd_toggle, mut auto_toggle, mut look) = (false, false, false);
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.set_max_width(ui.available_width().min(720.0));
            section_title(ui, t("启动", "Startup"), "");
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                setting_row(ui, t("登录时启动 LogonLoom", "Start LogonLoom when I sign in"), t("启动计划需要打开此选项", "Required for the startup plan"), |ui| {
                    if switch(ui, self.task_installed, self.task_known).clicked() {
                        task_toggle = Some(!self.task_installed);
                    }
                });
                if let Some(p) = &self.task_problem {
                    let (bg, border, fg) = Tone::Red.colors();
                    Frame::new().fill(bg).stroke(Stroke::new(1.0, border)).corner_radius(8).inner_margin(Margin::symmetric(12, 10)).outer_margin(Margin { left: 12, right: 12, top: 0, bottom: 12 }).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(ico(I_WARN, 15.0, DANGER()));
                            ui.vertical(|ui| {
                                ui.set_max_width((ui.available_width() - 80.0).max(160.0));
                                ui.spacing_mut().item_spacing.y = 2.0;
                                let (what, path) = p.split_once('\n').unwrap_or((p, ""));
                                ui.add(egui::Label::new(txt(what, 13.0, fg)).wrap());
                                if !path.is_empty() {
                                    ui.add(egui::Label::new(RichText::new(path).monospace().color(TEXT2())).wrap());
                                }
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if button(ui, t("修复", "Repair")).clicked() {
                                    repair = true;
                                }
                            });
                        });
                    });
                }
                divider(ui);
                setting_row(ui, t("启动应用通知", "Startup app notifications"), t("新增启动应用时通知我", "Notify me when a startup app is added"), |ui| {
                    if switch(ui, self.cfg.notify_new_entries, true).clicked() {
                        self.cfg.notify_new_entries = !self.cfg.notify_new_entries;
                        notify_changed = true;
                    }
                });
                divider(ui);
                // Nothing to set: it says what the shields in the list mean.
                Frame::new().inner_margin(Margin::symmetric(16, 12)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 2.0;
                    ui.label(ico_txt(I_SHIELD, t("管理员权限", "Administrator rights"), 13.0, FontFamily::Proportional, TEXT()));
                    ui.add(egui::Label::new(txt(t("更改带有盾牌图标的项目时，Windows 会请求你的许可，每次许可仅用于该项更改。LogonLoom 不以管理员身份运行，也不会在后台请求许可。", "When you change an item with a shield, Windows asks for your permission, and each approval covers that one change. LogonLoom doesn't run as administrator and never asks in the background."), 12.0, TEXT3())).wrap());
                });
            });
            ui.add_space(18.0);
            section_title(ui, t("更新", "Updates"), "");
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                let new = self.upd.available().map(|r| r.version.clone());
                let when = self.upd.checked.map(|c| if c.date_naive() == chrono::Local::now().date_naive() { tf!("上次检查：今天 {}", "Last checked: today {}", c.format("%H:%M")) } else { tf!("上次检查：{}", "Last checked: {}", c.format("%Y-%m-%d %H:%M")) });
                let (head, desc) = match (&new, when) {
                    _ if self.upd_checking => (t("正在检查更新…", "Checking for updates…").to_string(), String::new()),
                    (None, _) if self.upd_err.is_some() => (t("无法检查更新", "Couldn't check for updates").to_string(), self.upd_err.clone().unwrap()),
                    (Some(v), _) => (tf!("LogonLoom {} 可用", "LogonLoom {} is available", v), tf!("当前版本为 {}", "You have version {}", crate::VERSION)),
                    (None, Some(w)) => (t("LogonLoom 是最新版本", "LogonLoom is up to date").to_string(), w),
                    (None, None) => (format!("LogonLoom {}", crate::VERSION), t("尚未检查更新", "Updates haven't been checked yet").to_string()),
                };
                setting_row(ui, &head, &desc, |ui| {
                    if new.is_some() {
                        if primary_button(ui, t("更新…", "Update…")).clicked() {
                            self.upd_open = true;
                        }
                    } else {
                        ui.add_enabled_ui(!self.upd_checking, |ui| look = button(ui, t("检查更新", "Check for updates")).clicked());
                    }
                });
                divider(ui);
                setting_row(ui, t("自动检查更新", "Check for updates automatically"), t("每天向 GitHub 查询一次新版本", "Asks GitHub for a new version once a day"), |ui| {
                    upd_toggle = switch(ui, !self.cfg.no_update_check, true).clicked();
                });
                divider(ui);
                let can = !self.cfg.no_update_check;
                setting_row(ui, t("自动安装更新", "Install updates automatically"), t("在后台下载并安装新版本，不再询问。LogonLoom 窗口打开或正在启动应用时会等待。", "Downloads and installs new versions in the background without asking. Waits while this window is open or apps are starting."), |ui| {
                    auto_toggle = switch(ui, can && self.cfg.auto_update, can).clicked();
                });
            });
            ui.add_space(18.0);
            section_title(ui, t("语言", "Language"), "");
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                setting_row(ui, "语言 / Language", "", |ui| {
                    if let Some(i) = segmented(ui, &[("简体中文".into(), None), ("English".into(), None)], self.cfg.english as usize) {
                        self.cfg.english = i == 1;
                        lang_changed = true;
                    }
                });
            });
            ui.add_space(18.0);
            section_title(ui, t("数据", "Data"), "");
            card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                let root = paths::root().display().to_string();
                setting_row(ui, t("数据文件夹", "Data folder"), &root, |ui| {
                    if button(ui, t("打开", "Open")).clicked() {
                        let _ = std::process::Command::new("explorer.exe").arg(paths::root()).spawn();
                    }
                    if icon_button(ui, I_COPY, t("复制路径", "Copy path")).clicked() {
                        ui.ctx().copy_text(root.clone());
                        copied = true;
                    }
                });
                divider(ui);
                let exe = paths::exe().display().to_string();
                setting_row(ui, t("安装位置", "Install location"), &exe, |ui| {
                    if button(ui, t("打开", "Open")).clicked() {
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
                setting_row(ui, &format!("LogonLoom {}", crate::VERSION), t("基于 MIT 许可证授权。致谢 StartQueue、TidyWindow、Windows Startup App Manager、WinStart 等开源项目，详见 ACKNOWLEDGMENTS.md。", "MIT License. Thanks to StartQueue, TidyWindow, Windows Startup App Manager, WinStart and other open-source projects. See ACKNOWLEDGMENTS.md."), |_| {});
            });
            ui.add_space(16.0);
        });
        if copied {
            self.toast(ctx, t("路径已复制", "Path copied"), Tone::Green, None);
        }
        if look {
            self.check_update(ctx);
        }
        if upd_toggle {
            let off = !self.cfg.no_update_check;
            self.set_cfg(ctx, |c| c.no_update_check = off);
        }
        if auto_toggle {
            let on = !self.cfg.auto_update;
            self.set_cfg(ctx, |c| c.auto_update = on);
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
            if lang_changed {
                // Entry texts come from the scan.
                self.start_scan(ctx, false);
            }
        }
        if let Some(on) = task_toggle {
            self.change(ctx, t("正在更改登录任务…", "Updating the sign-in task…"), move || {
                if on { takeover::install_self_task() } else { takeover::uninstall_self_task(false) }?;
                Ok((if on { t("已打开“登录时启动 LogonLoom”。", "LogonLoom now starts when you sign in.") } else { t("已关闭“登录时启动 LogonLoom”。", "LogonLoom no longer starts when you sign in.") }).into())
            });
        }
        if repair {
            self.change(ctx, t("正在修复登录任务…", "Repairing the sign-in task…"), || takeover::install_self_task().map(|_| t("修复完成。", "Repair complete.").into()));
        }
    }
}

// ---------------------------------------------------------------- acting out a script (`--ui --play=<file> --root=<dir>`)

/// A played script only writes the journal in its own folder, never a Windows setting.
fn play_write(e: &StartupEntry, on: bool, action: Action) -> Result<changes::Record, String> {
    // Where Windows would ask, long enough to see the waiting.
    std::thread::sleep(std::time::Duration::from_millis(if e.needs_admin { 1500 } else { 250 }));
    let before = changes::capture(e)?;
    let after = changes::target(&before, on);
    let r = changes::Record { op_id: core::new_id(), at: chrono::Local::now(), entry_id: e.id.clone(), entry_name: e.name.clone(), source: e.source_label.clone(), action, status: Status::Completed, before, after, managed_item: None, undo_of: None, note: "play".into(), error: String::new() };
    core::append_jsonl(&paths::changes(), &r).map_err(|e| e.to_string())?;
    Ok(r)
}

fn play_undo(r: changes::Record) -> Result<String, String> {
    let u = changes::Record { op_id: core::new_id(), at: chrono::Local::now(), action: Action::Undo, undo_of: Some(r.op_id.clone()), before: r.after.clone(), after: r.before.clone(), ..r };
    core::append_jsonl(&paths::changes(), &u).map_err(|e| e.to_string())?;
    Ok(String::new())
}

/// One step per line: `click|dbl|rclick|move X Y`, `key NAME`, `ctrl NAME`, `text …`, `over`, `drop FILE`, `wait MS`, `shot FILE`,
/// or demo UI actions (`edit ID`, `preset none|bg|custom`, `prio ...`, `eco 0|1`, `io ...`, `affinity ...`, `scroll_end`, `detect`).
struct Play {
    steps: std::collections::VecDeque<Vec<String>>,
    actions: std::collections::VecDeque<Vec<String>>,
    next: std::time::Instant,
    at: egui::Pos2,
    shot: Option<String>,
    /// A file is being held over the window.
    over: bool,
}

impl Play {
    fn load(file: &str) -> Self {
        let mut steps = std::collections::VecDeque::new();
        for l in std::fs::read_to_string(file).unwrap_or_default().lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let w: Vec<String> = l.split_whitespace().map(str::to_string).collect();
            let one = |s: &str| vec![s.to_string()];
            let mv = |w: &[String]| vec!["move".to_string(), w[1].clone(), w[2].clone()];
            match w[0].as_str() {
                "click" => steps.extend([mv(&w), one("down"), one("up")]),
                "dbl" => steps.extend([mv(&w), one("down"), one("up"), one("down"), one("up")]),
                "rclick" => steps.extend([mv(&w), one("rdown"), one("rup")]),
                "text" => steps.push_back(vec!["text".into(), l[4..].trim().into()]),
                "drop" => steps.extend([one("drop"), std::iter::once("dropped".to_string()).chain(w[1..].iter().cloned()).collect()]),
                _ => steps.push_back(w),
            }
        }
        Play { steps, actions: std::collections::VecDeque::new(), next: std::time::Instant::now() + std::time::Duration::from_millis(1500), at: egui::Pos2::ZERO, shot: None, over: false }
    }

    fn feed(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        use std::time::{Duration, Instant};
        for e in &raw.events {
            if let egui::Event::Screenshot { image, .. } = e {
                if let Some(f) = self.shot.take() {
                    let rgba: Vec<u8> = image.pixels.iter().flat_map(|c| c.to_srgba_unmultiplied()).collect();
                    let _ = crate::shot::write_png(std::path::Path::new(&f), image.size[0], image.size[1], &rgba);
                }
            }
        }
        // The real mouse and keyboard stay out of it.
        raw.events.clear();
        raw.focused = true;
        if self.over {
            raw.hovered_files.push(Default::default());
        }
        if self.shot.is_some() || Instant::now() < self.next {
            return;
        }
        self.next = Instant::now() + Duration::from_millis(45);
        let Some(s) = self.steps.pop_front() else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        };
        let num = |i: usize| s.get(i).and_then(|x| x.parse::<f32>().ok()).unwrap_or(0.0);
        let button = |pos, button, pressed| egui::Event::PointerButton { pos, button, pressed, modifiers: Default::default() };
        match s[0].as_str() {
            "move" => {
                self.at = egui::pos2(num(1), num(2));
                raw.events.push(egui::Event::PointerMoved(self.at));
            }
            "down" => raw.events.push(button(self.at, egui::PointerButton::Primary, true)),
            "up" => raw.events.push(button(self.at, egui::PointerButton::Primary, false)),
            "rdown" => raw.events.push(button(self.at, egui::PointerButton::Secondary, true)),
            "rup" => raw.events.push(button(self.at, egui::PointerButton::Secondary, false)),
            "text" => raw.events.push(egui::Event::Text(s[1].clone())),
            k @ ("key" | "ctrl") => {
                let modifiers = if k == "ctrl" { egui::Modifiers { ctrl: true, command: true, ..Default::default() } } else { Default::default() };
                raw.modifiers = modifiers;
                if let Some(key) = s.get(1).and_then(|n| egui::Key::from_name(n)) {
                    for pressed in [true, false] {
                        raw.events.push(egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers });
                    }
                }
            }
            // As if this file had been dragged here.
            "over" => self.over = true,
            "drop" => self.over = false,
            "dropped" => raw.dropped_files.push(egui::DroppedFile { path: Some(s[1..].join(" ").into()), ..Default::default() }),
            "focus" => ctx.send_viewport_cmd(egui::ViewportCommand::Focus),
            "wait" => self.next = Instant::now() + Duration::from_millis(num(1) as u64),
            "shot" => {
                self.shot = s.get(1).cloned();
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
            }
            "edit" | "preset" | "prio" | "eco" | "io" | "affinity" | "scroll_end" | "detect" => {
                self.actions.push_back(s);
            }
            _ => {}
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

const SHOT_TABS: [(Tab, &str); 6] = [(Tab::Inventory, "1-inventory"), (Tab::Managed, "2-orchestration"), (Tab::Timeline, "3-timeline"), (Tab::History, "4-history"), (Tab::Settings, "5-settings"), (Tab::Scripts, "6-scripts")];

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_app_is_offered_once_and_the_right_way() {
        let app = |name: &str, args: &str| {
            let mut a = apps::from_file(&format!(r"C:\nowhere\{name}.exe")).unwrap();
            a.target.args = args.into();
            a
        };
        let mut list = vec![app("Chat", ""), app("Mail", ""), app("Notes", ""), app("Browser", "--app=x"), app("Browser", "")];
        list[2].running = true;
        let entries = [("run:mail", "Mail Helper", r"C:\NOWHERE\mail.exe"), ("run:old", "Old Tool", r"C:\nowhere\old.exe")].map(|(a, b, c)| (a.to_string(), b.to_string(), Some(c.to_string())));
        let rows = pick_rows(list, &entries, &[app("Chat", "").item(), app("Browser", "--app=x").item()]);
        let how = |n: &str| rows.iter().filter(|r| r.name == n).map(|r| &r.how).collect::<Vec<_>>();
        assert_eq!(rows.len(), 6);
        assert!(matches!(how("Chat")[..], [How::Planned]));
        assert!(matches!(how("Mail")[..], [How::Take(id)] if id == "run:mail"), "what Windows starts is taken over, never added twice");
        assert!(matches!(how("Old Tool")[..], [How::Take(_)]));
        assert!(matches!(how("Browser")[..], [How::Add(_), How::Planned]), "one exe, two apps");
        assert!(rows.iter().rev().take(2).all(|r| r.how == How::Planned));
        let names = |q: &str| pick_shown(&rows, q).0.iter().map(|r| r.name.clone()).collect::<Vec<_>>();
        assert_eq!((names("")[0].as_str(), pick_shown(&rows, "").1), ("Notes", 1));
        assert_eq!(names(" O"), ["Old Tool", "Notes", "Browser", "Browser"]);
        assert!(names("zzz").is_empty());
    }

    const REST: f32 = 16.0;

    fn way(from: [f32; 2], y: f32) -> Glide {
        Glide { from, to: [y, y + REST], start: 0.0, secs: 0.5, seen: 0 }
    }

    #[test]
    fn the_bar_stays_short_and_never_turns_back() {
        for dist in [1.0f32, 10.0, 24.0, 40.0, 80.0, 200.0, 600.0] {
            for y in [300.0 + dist, 300.0 - dist] {
                let g = way([300.0, 300.0 + REST], y);
                assert_eq!((g.at(0.0, true).map(f32::round), g.at(1.0, true)), (g.from, g.to));
                let mut last = g.from;
                for k in 0..=500 {
                    let v = g.at(k as f32 / 500.0, true);
                    let long = v[1] - v[0];
                    assert!(long > REST - 0.1 && long < REST + STRETCH + 0.1, "{dist} {k}: {long}");
                    assert!((0..2).all(|i| (v[i] - last[i]) * (y - 300.0).signum() > -0.1), "{dist} {k}: {last:?} -> {v:?}");
                    last = v;
                }
            }
        }
    }

    #[test]
    fn sent_elsewhere_on_its_way_the_bar_does_not_grow_or_jump() {
        for turn in [0.1f32, 0.3, 0.34, 0.5, 0.8] {
            let mut from = [0.0, REST];
            for n in 0..20 {
                let g = way(from, [240.0, 40.0, 200.0, 0.0][n % 4]);
                let v = g.at(0.0, true);
                assert!((v[0] - from[0]).abs() < 0.1 && (v[1] - from[1]).abs() < 0.1, "{turn} {n}: jumps {from:?} -> {v:?}");
                from = g.at(turn, true);
                assert!(from[1] - from[0] < REST + STRETCH + 0.1, "{turn} {n}: {from:?}");
            }
        }
    }

    #[test]
    fn resource_limits_ui_helpers_format_and_merge() {
        assert_eq!(
            parse_extra_procs("OneDrive.Sync.Service.exe, FileCoAuth.exe，onedrive.sync.service.exe\nHelper.exe"),
            vec!["OneDrive.Sync.Service.exe", "FileCoAuth.exe", "Helper.exe"]
        );

        let topo = CpuTopology::from_cores(
            0xffff,
            &[
                limits::CoreInfo { mask: 0x00ff, efficiency_class: 1 },
                limits::CoreInfo { mask: 0xff00, efficiency_class: 0 },
            ],
            1,
        );
        core::set_english(false);
        assert!(bg_saver_summary(&topo).contains("CPU 15"));
        let bg = ResourceLimits { preset: LimitPreset::BackgroundSaver, ..Default::default() };
        assert_eq!(limits_row_summary(&bg, &topo).as_deref(), Some("后台节能 · 单核"));
        let tip = limits_row_tooltip(&bg, &topo, None);
        assert!(tip.contains("进程优先级") && tip.contains("效率模式") && tip.contains("CPU 15"));

        let none = ResourceLimits::default();
        assert_eq!(limits_row_summary(&none, &topo), None);

        let (m1, t1) = format_save_limit_toast("OneDrive", SaveLimitAction::Apply, 2, 0, 0);
        assert!(m1.contains("2") && t1 == Tone::Green);
        let (m2, t2) = format_save_limit_toast("App", SaveLimitAction::Apply, 1, 1, 0);
        assert!(m2.contains("管理员") && t2 == Tone::Yellow);
        let (m3, t3) = format_save_limit_toast("OneDrive", SaveLimitAction::Restore, 0, 0, 2);
        assert!(m3.contains("恢复") && t3 == Tone::Green);
        let (m4, t4) = format_save_limit_toast("OneDrive", SaveLimitAction::Apply, 0, 0, 0);
        assert!(m4.contains("启动时生效") && t4 == Tone::Green);

        // Auditor #2: bare-name `.exe` normalization & preserving unrelated full-path entries sharing a Group 2 basename.
        assert_eq!(norm_bare_exe("FileCoAuth"), "filecoauth.exe");
        assert_eq!(norm_bare_exe("FileCoAuth.EXE"), "filecoauth.exe");
        let scan = limits::RelatedScanResult {
            install_dir_companions: vec![limits::DetectedProcess {
                pid: 100,
                create_time: 10,
                name: "FileCoAuth.exe".into(),
                path: Some(r"C:\Program Files\App\FileCoAuth.exe".into()),
                rel_path: Some("FileCoAuth.exe".into()),
                depth: 0,
            }],
            newly_appeared_other: vec![limits::DetectedProcess {
                pid: 200,
                create_time: 20,
                name: "NotesSync.exe".into(),
                path: Some(r"C:\Program Files\Notes\NotesSync.exe".into()),
                rel_path: None,
                depth: 0,
            }],
            ..Default::default()
        };
        let existing = vec![
            r"D:\Other\FileCoAuth.exe".to_string(),
            "FileCoAuth".to_string(),
            "ManualHelper.exe".to_string(),
        ];
        // Unchecked FileCoAuth in Group 2 must drop bare "FileCoAuth" while preserving full path D:\Other\FileCoAuth.exe!
        let applied = apply_detect_extras(&existing, &scan, false, &HashSet::new(), &HashMap::new());
        assert_eq!(applied, vec![r"D:\Other\FileCoAuth.exe", "ManualHelper.exe"]);
        // Checked FileCoAuth (matched via norm_bare_exe) re-adds canonical "FileCoAuth.exe" without touching D:\Other\FileCoAuth.exe.
        let checked = HashSet::from([norm_bare_exe("FileCoAuth")]);
        let applied2 = apply_detect_extras(&existing, &scan, false, &checked, &HashMap::new());
        assert_eq!(applied2, vec![r"D:\Other\FileCoAuth.exe", "ManualHelper.exe", "FileCoAuth.exe"]);

        // Path cleanup, unsaved draft isolation on Detect launch, and disable-restore toast helpers.
        assert_eq!(clean_editor_path("  \"C:\\Program Files\\App\\App.exe\"  "), r"C:\Program Files\App\App.exe");
        let mut orig_it = ManagedItem::new("App", Target { kind: TargetKind::Exe, path: r"C:\App\app.exe".into(), args: String::new(), work_dir: String::new(), ps_bypass: false, use_pwsh: false });
        orig_it.limits.preset = LimitPreset::BackgroundSaver;
        assert_eq!(detect_launch_limits(true, &orig_it).preset, LimitPreset::None);
        assert_eq!(detect_launch_limits(false, &orig_it).preset, LimitPreset::BackgroundSaver);
        assert!(format_disable_restore_toast("App", 0, 0).is_none());
        let (dm1, dt1) = format_disable_restore_toast("App", 0, 2).unwrap();
        assert!(dm1.contains("2") && dt1 == Tone::Green);
        let (dm2, dt2) = format_disable_restore_toast("App", 1, 1).unwrap();
        assert!(dm2.contains("管理员") && dt2 == Tone::Yellow);
    }
}
