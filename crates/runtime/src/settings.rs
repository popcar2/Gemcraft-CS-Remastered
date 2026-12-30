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
static SHARP_TREES: AtomicBool = AtomicBool::new(false);
static TAB_ENRAGE: AtomicBool = AtomicBool::new(true);
static SKIP_HINTS: AtomicBool = AtomicBool::new(true);
static SCALE_TOOLTIPS: AtomicBool = AtomicBool::new(true);
static EXCLUSIVE: AtomicBool = AtomicBool::new(false);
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

/// Trees are drawn at the screen's resolution. Off (the default): at the
/// game's own resolution, then enlarged like the rest of the battlefield
/// (see flash::bitmapdata draw), so they match the ground around them.
/// GCCS_SHARP_TREES=0/1 overrides the saved choice.
pub fn sharp_trees() -> bool {
    SHARP_TREES.load(Relaxed)
}

/// Tab over a wave stone enrages the wave (see remaster.rs).
pub fn tab_enrage() -> bool {
    TAB_ENRAGE.load(Relaxed)
}

/// Battles load without the time the game adds for reading a tip (see
/// remaster::battle_loading). GCCS_SKIP_HINTS=0/1 overrides the saved choice.
pub fn skip_hints() -> bool {
    SKIP_HINTS.load(Relaxed)
}

/// The game's tooltips grow with the window as everything else does. Off:
/// half as fast, as in the original (see remaster::sync_projector_zoom).
pub fn scale_tooltips() -> bool {
    SCALE_TOOLTIPS.load(Relaxed)
}

/// Fullscreen has the screen to itself. Off (the default): it is a window
/// without borders over the whole screen.
pub fn exclusive_fullscreen() -> bool {
    EXCLUSIVE.load(Relaxed)
}

/// Changes whenever a setting that changes pictures changes.
pub fn looks() -> u32 {
    LOOKS.load(Relaxed)
}

pub fn set_lanczos(on: bool) {
    // (drawings on their way are finished as they were begun: what they
    // leave is remembered with the setting)
    crate::render::work::settle();
    LANCZOS.store(on, Relaxed);
    LOOKS.fetch_add(1, Relaxed);
    save();
}

pub fn set_sharp_trees(on: bool) {
    SHARP_TREES.store(on, Relaxed);
    save();
}

pub fn set_tab_enrage(on: bool) {
    TAB_ENRAGE.store(on, Relaxed);
    save();
}

pub fn set_skip_hints(on: bool) {
    SKIP_HINTS.store(on, Relaxed);
    save();
}

pub fn set_scale_tooltips(on: bool) {
    SCALE_TOOLTIPS.store(on, Relaxed);
    save();
}

pub fn set_exclusive_fullscreen(on: bool) {
    EXCLUSIVE.store(on, Relaxed);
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
        let p = parse(&s);
        VSYNC.store(p.vsync, Relaxed);
        MAX_FPS.store(p.max_fps, Relaxed);
        LANCZOS.store(p.lanczos, Relaxed);
        SHARP_TREES.store(p.sharp_trees, Relaxed);
        TAB_ENRAGE.store(p.tab_enrage, Relaxed);
        SKIP_HINTS.store(p.skip_hints, Relaxed);
        SCALE_TOOLTIPS.store(p.scale_tooltips, Relaxed);
        EXCLUSIVE.store(p.exclusive_fullscreen, Relaxed);
    }
    if let Some(v) = std::env::var_os("GCCS_LANCZOS") {
        LANCZOS.store(v != "0", Relaxed);
    }
    if let Some(v) = std::env::var_os("GCCS_SHARP_TREES") {
        SHARP_TREES.store(v != "0", Relaxed);
    }
    if let Some(v) = std::env::var_os("GCCS_SKIP_HINTS") {
        SKIP_HINTS.store(v != "0", Relaxed);
    }
}

fn save() {
    let p = file("remaster");
    if let Some(d) = p.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let text = format!(
        "vsync={}\nmax_fps={}\nlanczos={}\nsharp_trees={}\ntab_enrage={}\nskip_hints={}\nscale_tooltips={}\nexclusive_fullscreen={}\n",
        vsync() as u8,
        max_fps(),
        lanczos() as u8,
        sharp_trees() as u8,
        tab_enrage() as u8,
        skip_hints() as u8,
        scale_tooltips() as u8,
        exclusive_fullscreen() as u8
    );
    if let Err(e) = crate::files::write_whole(&p, text.as_bytes()) {
        eprintln!("could not save {}: {e}", p.display());
    }
}

/// What the settings file says.
#[derive(Debug, PartialEq)]
struct Saved {
    vsync: bool,
    max_fps: u32,
    lanczos: bool,
    sharp_trees: bool,
    tab_enrage: bool,
    skip_hints: bool,
    scale_tooltips: bool,
    exclusive_fullscreen: bool,
}

impl Default for Saved {
    fn default() -> Saved {
        Saved { vsync: true, max_fps: 0, lanczos: true, sharp_trees: false, tab_enrage: true, skip_hints: true, scale_tooltips: true, exclusive_fullscreen: false }
    }
}

/// Anything missing or odd is the default.
fn parse(s: &str) -> Saved {
    let mut o = Saved::default();
    for l in s.lines() {
        match l.split_once('=').map(|(k, v)| (k.trim(), v.trim())) {
            Some(("vsync", v)) => o.vsync = v != "0",
            Some(("max_fps", v)) => o.max_fps = v.parse().ok().filter(|f| FPS_CHOICES.contains(f)).unwrap_or(0),
            Some(("lanczos", v)) => o.lanczos = v != "0",
            Some(("sharp_trees", v)) => o.sharp_trees = v != "0",
            Some(("tab_enrage", v)) => o.tab_enrage = v != "0",
            Some(("skip_hints", v)) => o.skip_hints = v != "0",
            Some(("scale_tooltips", v)) => o.scale_tooltips = v != "0",
            Some(("exclusive_fullscreen", v)) => o.exclusive_fullscreen = v != "0",
            _ => {}
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::{parse, Saved};

    #[test]
    fn reads_settings() {
        assert_eq!(parse("vsync=0\nmax_fps=144\n"), Saved { vsync: false, max_fps: 144, ..Saved::default() });
        assert_eq!(parse("vsync=1\nmax_fps=7\nlanczos=0\n"), Saved { lanczos: false, ..Saved::default() });
        assert_eq!(parse("sharp_trees=1\n"), Saved { sharp_trees: true, ..Saved::default() });
        assert_eq!(parse("skip_hints=0\n"), Saved { skip_hints: false, ..Saved::default() });
        assert_eq!(parse("scale_tooltips=0\n"), Saved { scale_tooltips: false, ..Saved::default() });
        assert_eq!(parse("exclusive_fullscreen=1\n"), Saved { exclusive_fullscreen: true, ..Saved::default() });
        assert_eq!(parse("junk"), Saved::default());
    }
}
