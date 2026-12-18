//! Embeds the icon (resource 1), the manifest (DPI awareness, runs as the user) and version info,
//! using rc.exe from the Windows SDK.
use std::path::PathBuf;
use std::process::Command;

fn main() {
    let assets = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("assets");
    let (ico, man) = (assets.join("logonloom.ico"), assets.join("logonloom.manifest"));
    for p in [&ico, &man] {
        println!("cargo:rerun-if-changed={}", p.display());
    }
    println!("cargo:rerun-if-changed=build.rs");
    if !ico.is_file() {
        return;
    }
    let kits = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut rcs: Vec<PathBuf> = std::fs::read_dir(&kits).into_iter().flatten().flatten().map(|e| e.path().join(r"x64\rc.exe")).filter(|p| p.is_file()).collect();
    rcs.sort();
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let (rc, res) = (out.join("app.rc"), out.join("app.res"));
    let esc = |p: &PathBuf| p.display().to_string().replace('\\', "\\\\");
    let ver = std::env::var("CARGO_PKG_VERSION").unwrap();
    let num = format!("{},0", ver.replace('.', ","));
    // The description is the name Windows shows when it asks for permission.
    let text = format!(
        r#"1 ICON "{}"
1 24 "{}"
1 VERSIONINFO
FILEVERSION {num}
PRODUCTVERSION {num}
FILEOS 0x40004
FILETYPE 1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "FileDescription", "LogonLoom"
      VALUE "ProductName", "LogonLoom"
      VALUE "OriginalFilename", "logonloom.exe"
      VALUE "FileVersion", "{ver}"
      VALUE "ProductVersion", "{ver}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
        esc(&ico),
        esc(&man)
    );
    std::fs::write(&rc, text).unwrap();
    let ok = rcs.last().is_some_and(|x| Command::new(x).args(["/nologo", "/fo"]).arg(&res).arg(&rc).status().is_ok_and(|s| s.success()));
    if ok {
        println!("cargo:rustc-link-arg-bins={}", res.display());
        println!("cargo:rustc-link-arg-bins=/MANIFEST:NO");
        // Linked DLLs come from System32 only, never from next to the exe (which the user can write to).
        println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    } else {
        println!("cargo:warning=rc.exe not found or failed: no icon, and a blurred tray menu");
    }
}
