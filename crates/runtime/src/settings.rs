//! The player's settings for things the original game has no options for
//! (Options screen, "Remaster Options"). The game thread changes them; the
//! window's thread follows them at its next frame. They are kept in the
//! file `remaster` beside the saves' folder.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

/// The frame rate limits offered, in the order listed (0: unlimited).
pub const FPS_CHOICES: [u32; 9] = [30, 45, 60, 90, 120, 144, 165, 240, 0];

static VSYNC: AtomicBool = AtomicBool::new(true);
static MAX_FPS: AtomicU32 = AtomicU32::new(0);
static LANCZOS: AtomicBool = AtomicBool::new(true);
/// Bumped whenever a setting that changes pictures changes, so cached
/// drawings are made again.
static LOOKS: AtomicU32 = AtomicU32::new(0);

/// Drawings wait for the screen's refresh.
pub fn vsync() -> bool {
    VSYNC.load(Relaxed)
}

/// Most drawings a second (0: no limit).
pub fn max_fps() -> u32 {
    MAX_FPS.load(Relaxed)
}

/// Unsmoothed bitmaps are enlarged with a Lanczos filter (see
/// render::lanczos). GCCS_LANCZOS=0/1 overrides the saved choice.
pub fn lanczos() -> bool {
    LANCZOS.load(Relaxed)
}

/// Changes whenever a setting that changes pictures changes.
pub fn looks() -> u32 {
    LOOKS.load(Relaxed)
}

pub fn set_lanczos(on: bool) {
    LANCZOS.store(on, Relaxed);
    LOOKS.fetch_add(1, Relaxed);
    save();
}

pub fn set_vsync(on: bool) {
    VSYNC.store(on, Relaxed);
    save();
}

pub fn set_max_fps(fps: u32) {
    MAX_FPS.store(fps, Relaxed);
    save();
}

pub fn fps_label(fps: u32) -> String {
    if fps == 0 {
        "Unlimited".into()
    } else {
        fps.to_string()
    }
}

/// A file kept beside the saves' folder.
pub fn file(name: &str) -> std::path::PathBuf {
    let store = crate::flash::air::storage_dir();
    store.parent().map(|p| p.to_path_buf()).unwrap_or(store).join(name)
}

/// Read the saved settings (call once, before the window opens).
pub fn load() {
    if let Ok(s) = std::fs::read_to_string(file("remaster")) {
        let (vsync, fps, lanczos) = parse(&s);
        VSYNC.store(vsync, Relaxed);
        MAX_FPS.store(fps, Relaxed);
        LANCZOS.store(lanczos, Relaxed);
    }
    if let Some(v) = std::env::var_os("GCCS_LANCZOS") {
        LANCZOS.store(v != "0", Relaxed);
    }
}

fn save() {
    let p = file("remaster");
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let text = format!("vsync={}\nmax_fps={}\nlanczos={}\n", vsync() as u8, max_fps(), lanczos() as u8);
    if let Err(e) = std::fs::write(&p, text) {
        eprintln!("could not save {}: {e}", p.display());
    }
}

/// (vsync, frame rate limit, Lanczos filter); anything missing or odd is
/// the default.
fn parse(s: &str) -> (bool, u32, bool) {
    let (mut vsync, mut fps, mut lanczos) = (true, 0, true);
    for l in s.lines() {
        match l.split_once('=').map(|(k, v)| (k.trim(), v.trim())) {
            Some(("vsync", v)) => vsync = v != "0",
            Some(("max_fps", v)) => fps = v.parse().ok().filter(|f| FPS_CHOICES.contains(f)).unwrap_or(0),
            Some(("lanczos", v)) => lanczos = v != "0",
            _ => {}
        }
    }
    (vsync, fps, lanczos)
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn reads_settings() {
        assert_eq!(parse("vsync=0\nmax_fps=144\n"), (false, 144, true));
        assert_eq!(parse("vsync=1\nmax_fps=7\nlanczos=0\n"), (true, 0, false));
        assert_eq!(parse("junk"), (true, 0, true));
    }
}
