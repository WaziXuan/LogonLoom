//! Apps to choose from when adding one to the startup plan: what the Start menu lists (shortcuts and
//! Microsoft Store apps) and what has a window open now. Nobody should have to type a name or a path.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use windows::core::{Interface, PCWSTR, PWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, SIZE};
use windows::Win32::UI::Shell::{IEnumShellItems, IShellItem, IShellItemImageFactory, SHCreateItemFromParsingName, BHID_EnumItems, SIGDN, SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING, SIIGBF_ICONONLY};

use crate::core::{self, procs};
use crate::inventory;
use crate::orchestrate::{ManagedItem, Target, TargetKind};

/// Where Windows keeps apps by their id; opening such a path starts the app.
pub const STORE: &str = r"shell:AppsFolder\";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct App {
    pub name: String,
    pub target: Target,
    /// The program that will run, to recognize it elsewhere. Empty for a script.
    #[serde(default)]
    pub exe: String,
    /// The same in the form paths are compared in.
    #[serde(default)]
    key: String,
    #[serde(default)]
    pub running: bool,
    /// What Windows is asked for the icon of.
    #[serde(default)]
    pub icon: String,
}

impl App {
    fn new(name: String, kind: TargetKind, path: String, args: String, work_dir: String, exe: String, icon: String) -> Self {
        // Says only where the click came from.
        let args = if args.starts_with("--source-shortcut-location=") && !args.contains(' ') { String::new() } else { args };
        let key = if exe.is_empty() { String::new() } else { procs::normalize(&exe) };
        App { name, target: Target { kind, path, args, work_dir, ps_bypass: false, use_pwsh: false }, exe, key, running: false, icon }
    }

    pub fn item(&self) -> ManagedItem {
        ManagedItem::new(&self.name, self.target.clone())
    }

    /// Whether a program found elsewhere is this app. With arguments the same exe can be many apps.
    pub fn is(&self, normalized_exe: &str) -> bool {
        self.target.args.is_empty() && !self.key.is_empty() && self.key == normalized_exe
    }
}

/// Uninstallers, manuals and the like sit in the Start menu next to the app itself.
fn is_side_dish(name: &str) -> bool {
    let n = name.to_lowercase();
    ["uninstall", "卸载", "解除安装", "readme", "release notes", "documentation", "使用说明", "用户手册"].iter().any(|w| n.contains(w))
}

/// Everything there is to choose from, by name.
pub fn list() -> Vec<App> {
    crate::tasks::com_init();
    let store = std::thread::spawn(|| {
        crate::tasks::com_init();
        store_apps()
    });
    let mut out: Vec<App> = vec![];
    for var in ["ProgramData", "APPDATA"] {
        if let Some(d) = std::env::var_os(var) {
            shortcuts(&PathBuf::from(d).join(r"Microsoft\Windows\Start Menu\Programs"), 0, &mut out);
        }
    }
    out.extend(store.join().unwrap_or_default());
    let mut seen = HashSet::new();
    out.retain(|a| seen.insert((a.key.clone(), a.target.args.clone())));
    let running: HashSet<String> = procs::in_session().iter().filter_map(|p| p.path.as_deref()).map(procs::normalize).collect();
    for a in &mut out {
        a.running = a.target.args.is_empty() && !procs::is_generic_host(&a.exe) && running.contains(&a.key);
    }
    // Portable apps are in no menu, but they are found while they run.
    let known = seen.iter().map(|s| s.0.as_str()).collect();
    for exe in with_window(&known) {
        if let Some(mut a) = from_file(&exe) {
            a.running = true;
            out.push(a);
        }
    }
    out.sort_by_key(|a| a.name.to_lowercase());
    out
}

fn shortcuts(dir: &Path, depth: u8, out: &mut Vec<App>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        // What starts at sign-in anyway is on the startup page.
        if p.is_dir() {
            if depth < 4 && !p.file_name().is_some_and(|n| n.eq_ignore_ascii_case("Startup")) {
                shortcuts(&p, depth + 1, out);
            }
        } else if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("lnk")) {
            // (Installer: only the icon of a shortcut that Windows Installer resolves.)
            let a = from_file(&p.to_string_lossy());
            out.extend(a.filter(|a| !a.exe.is_empty() && Path::new(&a.exe).is_file() && !core::is_under_windows(&a.exe) && !is_side_dish(&a.name) && !a.key.contains(r"\microsoft\installer\")));
        }
    }
}

/// An app from a file the user picked or dropped. None = not something that can be started here.
pub fn from_file(path: &str) -> Option<App> {
    let path = path.trim().trim_matches('"');
    let p = Path::new(path);
    let stem = p.file_stem()?.to_string_lossy().to_string();
    let own = |s: &str| s.to_string();
    match p.extension()?.to_string_lossy().to_lowercase().as_str() {
        "exe" => {
            let name = inventory::facts::description(path).unwrap_or(stem);
            Some(App::new(name, TargetKind::Exe, own(path), String::new(), String::new(), own(path), own(path)))
        }
        "lnk" => match inventory::read_shortcut(path) {
            Some(l) if l.target.to_lowercase().ends_with(".exe") => Some(App::new(stem, TargetKind::Exe, l.target.clone(), l.args, l.work_dir, l.target, own(path))),
            _ => Some(App::new(stem, TargetKind::Shortcut, own(path), String::new(), String::new(), String::new(), own(path))),
        },
        "ps1" | "cmd" | "bat" | "vbs" | "js" => Some(App::new(stem, TargetKind::Script, own(path), String::new(), String::new(), String::new(), own(path))),
        _ => None,
    }
}

// ---------------------------------------------------------------- Microsoft Store apps

fn display_name(i: &IShellItem, what: SIGDN) -> Option<String> {
    unsafe {
        let p: PWSTR = i.GetDisplayName(what).ok()?;
        let s = p.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as _));
        s
    }
}

fn store_apps() -> Vec<App> {
    let mut out = vec![];
    unsafe {
        let w = core::wide("shell:AppsFolder");
        let Ok(folder) = SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(w.as_ptr()), None) else { return out };
        let Ok(items) = folder.BindToHandler::<_, IEnumShellItems>(None, &BHID_EnumItems) else { return out };
        loop {
            let mut one = [None];
            let mut n = 0u32;
            if items.Next(&mut one, Some(&mut n)).is_err() || n == 0 {
                return out;
            }
            let Some(i) = one[0].take() else { return out };
            let (Some(name), Some(id)) = (display_name(&i, SIGDN_NORMALDISPLAY), display_name(&i, SIGDN_PARENTRELATIVEPARSING)) else { continue };
            // Without its program it could not be told whether the app runs. Windows' own apps live in the Windows folder.
            if let Some(exe) = store_exe(&id).filter(|e| !core::is_under_windows(e)) {
                let path = format!("{STORE}{id}");
                out.push(App::new(name, TargetKind::Shortcut, path.clone(), String::new(), String::new(), exe, path));
            }
        }
    }
}

/// The program of a Store app. Its folder has the version in its name, so this is looked up each time.
/// `id` is `family!app`.
pub fn store_exe(id: &str) -> Option<String> {
    use windows::Win32::Storage::Packaging::Appx::{GetPackagePathByFullName, GetPackagesByPackageFamily};
    let (family, app) = id.split_once('!')?;
    let dir = unsafe {
        let f = core::wide(family);
        let (mut count, mut len) = (0u32, 0u32);
        let _ = GetPackagesByPackageFamily(PCWSTR(f.as_ptr()), &mut count, None, &mut len, None);
        if count == 0 || len == 0 {
            return None;
        }
        let (mut names, mut buf) = (vec![PWSTR::null(); count as usize], vec![0u16; len as usize]);
        if GetPackagesByPackageFamily(PCWSTR(f.as_ptr()), &mut count, Some(names.as_mut_ptr()), &mut len, Some(PWSTR(buf.as_mut_ptr()))).0 != 0 {
            return None;
        }
        let mut n = 1024u32;
        let mut path = vec![0u16; n as usize];
        if GetPackagePathByFullName(PCWSTR(names.first()?.0), &mut n, Some(PWSTR(path.as_mut_ptr()))).0 != 0 {
            return None;
        }
        core::from_wide(&path)
    };
    let exe = manifest_exe(&std::fs::read_to_string(Path::new(&dir).join("AppxManifest.xml")).ok()?, app)?;
    Some(Path::new(&dir).join(exe.replace('/', "\\")).to_string_lossy().into())
}

fn manifest_exe(xml: &str, app: &str) -> Option<String> {
    xml.split("<Application").skip(1).filter(|s| s.starts_with(char::is_whitespace)).find_map(|s| {
        let tag = &s[..s.find('>')?];
        let attr = |k: &str| {
            let at = tag.match_indices(k).find(|(i, _)| tag[..*i].ends_with(char::is_whitespace) && tag[i + k.len()..].trim_start().starts_with('='))?.0;
            let v = tag[at + k.len()..].trim_start().strip_prefix('=')?.trim_start();
            let q = v.chars().next().filter(|c| matches!(c, '"' | '\''))?;
            v[1..].split(q).next().map(str::to_string)
        };
        (attr("Id")? == app).then(|| attr("Executable"))?.filter(|e| e.to_lowercase().ends_with(".exe"))
    })
}

// ---------------------------------------------------------------- open windows

fn with_window(known: &HashSet<&str>) -> Vec<String> {
    use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetWindow, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible, GW_OWNER};
    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> windows::core::BOOL {
        unsafe {
            if IsWindowVisible(h).as_bool() && GetWindowTextLengthW(h) > 0 && GetWindow(h, GW_OWNER).is_err() {
                let mut pid = 0u32;
                GetWindowThreadProcessId(h, Some(&mut pid));
                // SAFETY: the set below, which outlives this call.
                (*(l.0 as *mut HashSet<u32>)).insert(pid);
            }
        }
        true.into()
    }
    let mut pids: HashSet<u32> = HashSet::new();
    let _ = unsafe { EnumWindows(Some(each), LPARAM(&mut pids as *mut _ as isize)) };
    pids.remove(&std::process::id());
    let own = std::env::current_exe().map(|p| procs::normalize(&p.to_string_lossy())).unwrap_or_default();
    pids.into_iter()
        .filter_map(procs::image_path)
        .filter(|p| !core::is_under_windows(p) && !procs::is_generic_host(p))
        .map(|p| (procs::normalize(&p), p))
        .filter(|(k, _)| !k.contains(r"\windowsapps\") && *k != own && !known.contains(k.as_str()))
        .collect::<std::collections::BTreeMap<_, _>>()
        .into_values()
        // (Not what an update has renamed and left behind while it still runs.)
        .filter(|p| matches!(procs::find_running_checked(p), Ok(Some(_))))
        .collect()
}

// ---------------------------------------------------------------- icons

/// The icon as Explorer shows it: side length, then RGBA with premultiplied alpha.
pub fn icon(of: &str, side: i32) -> Option<(usize, Vec<u8>)> {
    use windows::Win32::Graphics::Gdi::{DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS};
    unsafe {
        let w = core::wide(of);
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), None).ok()?;
        let bmp = item.cast::<IShellItemImageFactory>().ok()?.GetImage(SIZE { cx: side, cy: side }, SIIGBF_ICONONLY).ok()?;
        let mut b = BITMAP::default();
        GetObjectW(bmp.into(), std::mem::size_of::<BITMAP>() as i32, Some(&mut b as *mut _ as _));
        let mut out = None;
        if b.bmWidth == b.bmHeight && (1..=512).contains(&b.bmWidth) {
            let n = b.bmWidth as usize;
            // Negative height: top row first.
            let mut info = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: b.bmWidth, biHeight: -b.bmHeight, biPlanes: 1, biBitCount: 32, ..Default::default() }, ..Default::default() };
            let mut px = vec![0u8; n * n * 4];
            let dc = GetDC(None);
            if GetDIBits(dc, bmp, 0, n as u32, Some(px.as_mut_ptr() as _), &mut info, DIB_RGB_COLORS) == n as i32 {
                // Old icons without transparency say nothing about it.
                let opaque = px.chunks_exact(4).all(|p| p[3] == 0);
                for p in px.chunks_exact_mut(4) {
                    p.swap(0, 2);
                    if opaque {
                        p[3] = 255;
                    }
                }
                out = Some((n, px));
            }
            ReleaseDC(None, dc);
        }
        let _ = DeleteObject(bmp.into());
        out
    }
}

/// `logonloom --selftest apps`: what would be offered.
pub fn print() {
    let start = std::time::Instant::now();
    let l = list();
    let took = start.elapsed();
    for a in &l {
        println!("{}{:?}  {}  |  {} {}  |  {}", if a.running { "* " } else { "  " }, a.target.kind, a.name, a.target.path, a.target.args, a.exe);
    }
    let start = std::time::Instant::now();
    let n = l.iter().filter(|a| icon(&a.icon, 40).is_some()).count();
    // Whoever is offered as running must be recognized as running once it is in the plan.
    use crate::orchestrate::Launcher;
    for a in l.iter().filter(|a| a.running) {
        if !matches!(crate::orchestrate::SilentLauncher.find_running(&a.item()), Ok(Some(_))) {
            println!("NOT RECOGNIZED {}", a.name);
        }
    }
    println!("{} apps in {took:?}, {n} icons in {:?}", l.len(), start.elapsed());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_program_of_a_store_app() {
        let xml = r#"<Package><Applications>
            <Application Id="Tool" Executable="tool\helper.exe" EntryPoint="x">
            <Application
                Executable='app/My App.exe' Id = "App"><uap:VisualElements Id="No"/></Application>
            <Application Id="Web" StartPage="index.html"/></Applications></Package>"#;
        assert_eq!(manifest_exe(xml, "App").as_deref(), Some("app/My App.exe"));
        assert_eq!(manifest_exe(xml, "Tool").as_deref(), Some(r"tool\helper.exe"));
        assert_eq!((manifest_exe(xml, "Web"), manifest_exe(xml, "No")), (None, None));
    }

    #[test]
    fn a_file_says_what_it_is() {
        let a = from_file(r#""C:\nowhere\Some App.exe""#).unwrap();
        assert_eq!((a.name.as_str(), a.target.kind, a.target.path.as_str()), ("Some App", TargetKind::Exe, r"C:\nowhere\Some App.exe"));
        assert_eq!(from_file(r"C:\nowhere\sync.PS1").unwrap().target.kind, TargetKind::Script);
        assert!(from_file(r"C:\nowhere\notes.txt").is_none() && from_file("").is_none());
        assert!(is_side_dish("Uninstall Thing") && is_side_dish("卸载某某") && !is_side_dish("Everything"));
    }
}
