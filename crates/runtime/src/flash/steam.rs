//! com.amanitadesign.steam.FRESteamWorks: the game's Steam extension.
//!
//! Until the runtime talks to the Steam client (see the plan's Phase 6),
//! Steam reports itself unavailable; unlocked achievements are kept in a
//! queue so they can be sent once the client connection exists.

use super::*;

static mut PENDING: Vec<String> = Vec::new();

/// Achievements the game unlocked this session, not yet sent to Steam.
pub fn pending_achievements() -> &'static [String] {
    unsafe { &*std::ptr::addr_of!(PENDING) }
}

pub fn install(c: &mut Classes) {
    let s = define_class("com.amanitadesign.steam", "FRESteamWorks", c.event_dispatcher);
    unsafe { (*s).sealed = false };
    let no: NativeFn = |_, _| Ok(Val::FALSE);
    let nothing: NativeFn = |_, _| Ok(Val::UNDEF);
    for name in [
        "init",
        "requestStats",
        "storeStats",
        "resetAllStats",
        "isAchievement",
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
    for name in ["runCallbacks", "dispose", "addOverlayWorkaround", "setRichPresence", "clearRichPresence"] {
        method(s, name, nothing);
    }
    method(s, "setAchievement", |_, a| {
        let id = arg_string(a, 0)?;
        let p = unsafe { &mut *std::ptr::addr_of_mut!(PENDING) };
        if !p.contains(&id) {
            eprintln!("[steam] achievement unlocked: {id} (queued until Steam support lands)");
            p.push(id);
        }
        Ok(Val::FALSE)
    });
    method(s, "getStatInt", |_, _| Ok(Val::int(0)));
    method(s, "getStatFloat", |_, _| Ok(Val::num(0.0)));
    method(s, "getUserID", |_, _| ok_str("0"));
    method(s, "getAppID", |_, _| Ok(Val::int(0)));
    method(s, "getPersonaName", |_, _| ok_str(""));
    method(s, "getCurrentGameLanguage", |_, _| ok_str("english"));
    getter(s, "isReady", |_, _| Ok(Val::FALSE));
}
