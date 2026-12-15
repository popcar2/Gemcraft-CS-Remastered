//! Windows: put assets/icon.ico into the exe as its icon resource, so
//! Explorer and shortcuts show it. GNU targets compile the resource with
//! windres (`WINDRES`, else the mingw one, else `windres`), MSVC targets
//! with rc (`RC`, else `rc.exe`, else `llvm-rc`). Without such a tool the
//! exe is built without an icon resource (the window still gets its icon at
//! run time). Linux executables have no icon slot: nothing to do there.

use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-env-changed=WINDRES");
    println!("cargo:rerun-if-env-changed=RC");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let ico = dir.join("assets/icon.ico");
    let rc = out.join("icon.rc");
    // rc files take forward slashes on every host
    std::fs::write(&rc, format!("1 ICON \"{}\"\n", ico.display().to_string().replace('\\', "/"))).unwrap();
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    let built = if msvc { rc_exe(&rc, &out.join("icon.res")) } else { windres(&rc, &out.join("icon.o")) };
    match built {
        Some(obj) => println!("cargo:rustc-link-arg-bins={}", obj.display()),
        None => println!("cargo:warning=no resource compiler found: the exe gets no embedded icon"),
    }
}

fn windres(rc: &Path, obj: &Path) -> Option<PathBuf> {
    let tools = [std::env::var("WINDRES").ok(), Some("x86_64-w64-mingw32-windres".into()), Some("windres".into())];
    for tool in tools.into_iter().flatten() {
        let ok = Command::new(&tool).arg("--input").arg(rc).arg("--output-format=coff").arg("--output").arg(obj).status();
        if matches!(ok, Ok(s) if s.success()) {
            return Some(obj.to_path_buf());
        }
    }
    None
}

fn rc_exe(rc: &Path, res: &Path) -> Option<PathBuf> {
    let tools = [std::env::var("RC").ok(), Some("rc.exe".into()), Some("llvm-rc".into())];
    for tool in tools.into_iter().flatten() {
        let ok = Command::new(&tool).arg("/nologo").arg("/fo").arg(res).arg(rc).status();
        if matches!(ok, Ok(s) if s.success()) {
            return Some(res.to_path_buf());
        }
    }
    None
}
