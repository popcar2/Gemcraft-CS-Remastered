//! com.amanitadesign.steam.FRESteamWorks: the game's Steam extension,
//! backed by the installed Steam client (see `steamclient`).
//!
//! The game calls `init` once, `setAchievement` for each unlock, and again
//! for every achievement in a save when it loads one, so unlocks made while
//! Steam was closed reach Steam the next time the save is loaded with Steam
//! running. All of it goes to a process of its own (see `steamhelper`):
//! nothing Steam does can stop or delay the game. `init` is true once that
//! process runs, before it is known whether Steam does; the game only uses
//! it to decide whether to call `setAchievement`.
//!
//! Headless runs are tests and never connect, unless GCCS_STEAM=1;
//! GCCS_STEAM=0 keeps window runs off Steam too.
//! GCCS_STEAM_CHECK=ID,ID prints whether the player has those achievements
//! once the client's stats arrive (it unlocks nothing); GCCS_STEAM_UNLOCK=ID
//! unlocks one achievement (a development check of the unlock path).

use super::*;
use crate::steamhelper::Helper;
use std::path::PathBuf;

struct State {
    helper: Option<Helper>,
    /// frames until the next look at whether the helper still runs
    look_in: u32,
    /// the unlocks handed over, for `isAchievement`
    unlocked: Vec<String>,
}

static mut STATE: State = State { helper: None, look_in: 0, unlocked: Vec::new() };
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
    if s.helper.is_some() {
        return true;
    }
    if !unsafe { ENABLED } || crate::log::env_flag!("GCCS_NO_STEAM") {
        return false;
    }
    let Some(id) = app_id() else {
        eprintln!("[steam] no steam_appid.txt beside the game: achievements are off");
        return false;
    };
    match Helper::start(id) {
        Ok(h) => {
            s.helper = Some(h);
            true
        }
        Err(e) => {
            eprintln!("[steam] could not start the Steam helper: {e}; the game runs without achievements");
            false
        }
    }
}

/// Once a frame: notice when the helper has ended.
pub fn tick() {
    let s = state();
    let Some(h) = s.helper.as_mut() else { return };
    if s.look_in > 0 {
        s.look_in -= 1;
        return;
    }
    s.look_in = 60;
    if h.ended() {
        s.helper = None;
    }
}

fn set_achievement(id: String) -> bool {
    let s = state();
    let Some(h) = s.helper.as_mut() else { return false };
    // (a helper that is gone is reported by `tick`)
    let ok = h.unlock(&id);
    if ok && !s.unlocked.contains(&id) {
        s.unlocked.push(id);
    }
    ok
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
        state().helper = None;
        Ok(Val::UNDEF)
    });
    method(s, "storeStats", |_, _| Ok(Val::bool(state().helper.is_some())));
    method(s, "setAchievement", |_, a| Ok(Val::bool(set_achievement(arg_string(a, 0)?))));
    method(s, "isAchievement", |_, a| {
        let id = arg_string(a, 0)?;
        Ok(Val::bool(state().unlocked.contains(&id)))
    });
    method(s, "getStatInt", |_, _| Ok(Val::int(0)));
    method(s, "getStatFloat", |_, _| Ok(Val::num(0.0)));
    method(s, "getUserID", |_, _| ok_str("0"));
    method(s, "getAppID", |_, _| Ok(Val::int(app_id().unwrap_or(0) as i32)));
    method(s, "getPersonaName", |_, _| ok_str(""));
    method(s, "getCurrentGameLanguage", |_, _| ok_str("english"));
    getter(s, "isReady", |_, _| Ok(Val::bool(state().helper.is_some())));
}
