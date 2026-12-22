//! com.amanitadesign.steam.FRESteamWorks: the game's Steam extension,
//! backed by the installed Steam client (see `steamclient`).
//!
//! The game calls `init` once, `setAchievement` for each unlock, and again
//! for every achievement in a save when it loads one, so unlocks made while
//! Steam was closed reach Steam the next time the save is loaded with Steam
//! running. Like the original extension, `setAchievement` also stores the
//! stats. An unlock the client cannot take yet (its stats for the game have
//! not arrived) is retried every frame.
//!
//! Headless runs are tests and never connect, unless GCCS_STEAM=1;
//! GCCS_STEAM=0 keeps window runs off Steam too.
//! GCCS_STEAM_CHECK=ID,ID prints whether the player has those achievements
//! once the client's stats arrive (it unlocks nothing); GCCS_STEAM_UNLOCK=ID
//! unlocks one achievement (a development check of the unlock path).

use super::*;
use crate::steamclient::Steam;
use std::path::PathBuf;

struct State {
    steam: Option<Steam>,
    /// unlocks waiting for the client
    pending: Vec<String>,
    /// when to try them again (the client may refuse one for good, and
    /// each try is a call into it)
    retry_at: Option<std::time::Instant>,
    checked: bool,
}

static mut STATE: State = State { steam: None, pending: Vec::new(), retry_at: None, checked: false };
static mut ENABLED: bool = true;
static mut GAME_DIR: Option<PathBuf> = None;

fn state() -> &'static mut State {
    // the game and its frames run on the main thread only
    unsafe { &mut *std::ptr::addr_of_mut!(STATE) }
}

/// Where the game is (for steam_appid.txt), and whether Steam may be used
/// (not in headless runs). Called before the game starts.
pub fn configure(game_dir: PathBuf, headless: bool) {
    unsafe {
        GAME_DIR = Some(game_dir);
        // GCCS_STEAM=0: never (window test runs keep off the player's account)
        let env = std::env::var("GCCS_STEAM").ok();
        ENABLED = env.as_deref() != Some("0") && (!headless || env.is_some());
    }
}

/// The game's Steam app id, from steam_appid.txt beside it.
fn app_id() -> Option<u32> {
    let dir = unsafe { (*std::ptr::addr_of!(GAME_DIR)).clone() }?;
    std::fs::read_to_string(dir.join("steam_appid.txt")).ok()?.trim().parse().ok()
}

fn init() -> bool {
    let s = state();
    if s.steam.is_some() {
        return true;
    }
    if !unsafe { ENABLED } {
        return false;
    }
    let Some(id) = app_id() else {
        eprintln!("[steam] no steam_appid.txt beside the game: achievements are off");
        return false;
    };
    match Steam::connect(id) {
        Ok(st) => {
            eprintln!("[steam] connected (app {id})");
            s.steam = Some(st);
            true
        }
        Err(e) => {
            eprintln!("[steam] not connected: {e}; the game runs without achievements");
            false
        }
    }
}

/// Once a frame: read the client's messages, send waiting unlocks.
pub fn tick() {
    let s = state();
    let Some(st) = s.steam.as_mut() else { return };
    st.pump();
    if !st.stats_ready() {
        return;
    }
    if !s.checked {
        s.checked = true;
        if let Ok(ids) = std::env::var("GCCS_STEAM_CHECK") {
            for id in ids.split(',').map(str::trim).filter(|i| !i.is_empty()) {
                eprintln!("[steam] {id}: {:?}", st.achievement(id));
            }
        }
        if let Ok(id) = std::env::var("GCCS_STEAM_UNLOCK") {
            let ok = st.set_achievement(id.trim());
            eprintln!("[steam] unlock {id}: {}", if ok { "accepted" } else { "refused" });
        }
    }
    if s.pending.is_empty() || s.retry_at.is_some_and(|t| std::time::Instant::now() < t) {
        return;
    }
    s.pending.retain(|id| {
        let sent = st.set_achievement(id);
        if sent {
            eprintln!("[steam] achievement sent: {id}");
        }
        !sent
    });
    s.retry_at = (!s.pending.is_empty()).then(|| std::time::Instant::now() + std::time::Duration::from_secs(10));
}

fn set_achievement(id: String) -> bool {
    let s = state();
    let Some(st) = s.steam.as_mut() else { return false };
    if st.achievement(&id) == Some(true) {
        return true;
    }
    if st.stats_ready() && st.set_achievement(&id) {
        eprintln!("[steam] achievement sent: {id}");
        return true;
    }
    if !s.pending.contains(&id) {
        s.pending.push(id);
    }
    true
}

pub fn install(c: &mut Classes) {
    let s = define_class("com.amanitadesign.steam", "FRESteamWorks", c.event_dispatcher);
    unsafe { (*s).sealed = false };
    let no: NativeFn = |_, _| Ok(Val::FALSE);
    let nothing: NativeFn = |_, _| Ok(Val::UNDEF);
    for name in [
        "requestStats",
        "resetAllStats",
        "clearAchievement",
        "isOverlayEnabled",
        "activateGameOverlay",
        "setStatInt",
        "setStatFloat",
        "useCrashHandler",
        "isSubscribedApp",
        "isDLCInstalled",
    ] {
        method(s, name, no);
    }
    for name in ["addOverlayWorkaround", "setRichPresence", "clearRichPresence"] {
        method(s, name, nothing);
    }
    method(s, "init", |_, _| Ok(Val::bool(init())));
    method(s, "runCallbacks", |_, _| {
        tick();
        Ok(Val::UNDEF)
    });
    method(s, "dispose", |_, _| {
        state().steam = None;
        Ok(Val::UNDEF)
    });
    method(s, "storeStats", |_, _| Ok(Val::bool(state().steam.is_some())));
    method(s, "setAchievement", |_, a| Ok(Val::bool(set_achievement(arg_string(a, 0)?))));
    method(s, "isAchievement", |_, a| {
        let id = arg_string(a, 0)?;
        Ok(Val::bool(state().steam.as_ref().and_then(|st| st.achievement(&id)).unwrap_or(false)))
    });
    method(s, "getStatInt", |_, _| Ok(Val::int(0)));
    method(s, "getStatFloat", |_, _| Ok(Val::num(0.0)));
    method(s, "getUserID", |_, _| ok_str("0"));
    method(s, "getAppID", |_, _| Ok(Val::int(app_id().unwrap_or(0) as i32)));
    method(s, "getPersonaName", |_, _| ok_str(""));
    method(s, "getCurrentGameLanguage", |_, _| ok_str("english"));
    getter(s, "isReady", |_, _| Ok(Val::bool(state().steam.is_some())));
}
