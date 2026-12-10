//! Ask for the dedicated GPU on machines that have two (laptops).
//!
//! Frames are drawn on the CPU; the GPU uploads each one and puts it on
//! the screen. On a laptop with switchable graphics that still runs on the
//! integrated GPU unless the program asks otherwise:
//!
//! - Windows: the NVIDIA and AMD drivers look for the exported variables
//!   `NvOptimusEnablement` and `AmdPowerXpressRequestHighPerformance`.
//! - Linux: PRIME render offload, chosen with environment variables before
//!   the OpenGL context exists: NVIDIA's `__NV_PRIME_RENDER_OFFLOAD` and
//!   `__GLX_VENDOR_LIBRARY_NAME`, or Mesa's `DRI_PRIME` for an AMD or Intel
//!   discrete GPU. Variables the player set already are left alone.
//!
//! GCCS_GPU=integrated keeps the default GPU.

#[cfg(windows)]
mod exports {
    #[no_mangle]
    #[used]
    pub static NvOptimusEnablement: u32 = 1;
    #[no_mangle]
    #[used]
    pub static AmdPowerXpressRequestHighPerformance: u32 = 1;
    // Linker directives in the object file export both variables from the
    // executable (the GNU and Microsoft linkers both read this section).
    #[used]
    #[link_section = ".drectve"]
    static EXPORTS: [u8; 83] = *b" -export:NvOptimusEnablement,data -export:AmdPowerXpressRequestHighPerformance,data";
}

/// Set up the request. Call first thing in `main`, before other threads.
pub fn prefer_discrete() {
    if std::env::var("GCCS_GPU").is_ok_and(|v| v.eq_ignore_ascii_case("integrated")) {
        return;
    }
    #[cfg(target_os = "linux")]
    linux::prefer_discrete();
}

#[cfg(target_os = "linux")]
mod linux {
    use std::path::Path;

    fn read(p: &Path) -> String {
        std::fs::read_to_string(p).map(|s| s.trim().to_string()).unwrap_or_default()
    }

    fn set_default(k: &str, v: &str) {
        if std::env::var_os(k).is_none() {
            // single-threaded here: called at the start of main
            std::env::set_var(k, v);
        }
    }

    pub fn prefer_discrete() {
        let Ok(rd) = std::fs::read_dir("/sys/class/drm") else { return };
        let mut seen = std::collections::HashSet::new();
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with("card") || name.contains('-') {
                continue;
            }
            let dev = e.path().join("device");
            let Ok(real) = std::fs::canonicalize(&dev) else { continue };
            if !seen.insert(real) {
                continue;
            }
            // the GPU the firmware booted with drives the screen; another
            // one is the dedicated GPU of a switchable-graphics laptop
            if read(&dev.join("boot_vga")) != "0" {
                continue;
            }
            let driver = std::fs::read_link(dev.join("driver"))
                .ok()
                .and_then(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()))
                .unwrap_or_default();
            match (read(&dev.join("vendor")).as_str(), driver.as_str()) {
                ("0x10de", "nvidia") => {
                    set_default("__NV_PRIME_RENDER_OFFLOAD", "1");
                    set_default("__GLX_VENDOR_LIBRARY_NAME", "nvidia");
                    return;
                }
                ("0x1002" | "0x8086" | "0x10de", "amdgpu" | "radeon" | "i915" | "xe" | "nouveau") => {
                    set_default("DRI_PRIME", "1");
                    return;
                }
                _ => {}
            }
        }
    }
}

/// Print the GPU OpenGL runs on (once, after the context exists).
pub fn report() {
    use miniquad::gl;
    let s = |n| unsafe {
        let p = gl::glGetString(n);
        if p.is_null() {
            String::new()
        } else {
            std::ffi::CStr::from_ptr(p as *const std::ffi::c_char).to_string_lossy().into_owned()
        }
    };
    // GL_RENDERER (0x1F01) is not among miniquad's constants
    let r = s(0x1F01);
    if !r.is_empty() {
        eprintln!("[gpu] {r} ({})", s(gl::GL_VENDOR));
    }
}
