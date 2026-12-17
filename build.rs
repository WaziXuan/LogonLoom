//! Embeds assets/logonloom.ico as icon resource 1, using rc.exe from the Windows SDK.
use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=assets/logonloom.ico");
    println!("cargo:rerun-if-changed=build.rs");
    let ico = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("assets").join("logonloom.ico");
    if !ico.is_file() {
        return;
    }
    let kits = PathBuf::from(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let mut rcs: Vec<PathBuf> = std::fs::read_dir(&kits).into_iter().flatten().flatten().map(|e| e.path().join(r"x64\rc.exe")).filter(|p| p.is_file()).collect();
    rcs.sort();
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let (rc, res) = (out.join("icon.rc"), out.join("icon.res"));
    std::fs::write(&rc, format!("1 ICON \"{}\"\n", ico.display().to_string().replace('\\', "\\\\"))).unwrap();
    let ok = rcs.last().is_some_and(|x| Command::new(x).args(["/nologo", "/fo"]).arg(&res).arg(&rc).status().is_ok_and(|s| s.success()));
    if ok {
        println!("cargo:rustc-link-arg-bins={}", res.display());
    } else {
        println!("cargo:warning=rc.exe not found or failed: the exe will have no icon");
    }
}
