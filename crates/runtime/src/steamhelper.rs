//! The process that talks to Steam for the game.
//!
//! Steam's client library ends the process it lives in when its connection
//! to Steam breaks ("fatal stalled cross-thread pipe ... Fatal assert;
//! application exiting": Steam closed, restarted or crashed in the middle
//! of a call), and a call waits up to three minutes for a Steam that hangs.
//! Neither can be caught or cut short from inside. So the library is never
//! loaded into the game: the game starts this same program once more with
//! `--steam-helper APPID`, and only that process connects.
//!
//! A thread of the game looks after the helper: it writes the achievement
//! ids to the helper's standard input, one a line, and when the helper ends
//! (Steam is not running yet, was restarted, broke the connection) it
//! starts another one a little later and hands it every id again. The game
//! itself never waits for any of this. The end of the input (the game
//! closed or crashed) ends the helper.
//!
//! Steam looks up the process id of whoever connects and hangs up on those
//! it cannot find, a few seconds later. A Steam from Flatpak sees only the
//! processes of its own sandbox, so there the helper is started inside that
//! sandbox (see `flatpak`).

use crate::steamclient::{self, Steam};
use std::io::{BufRead, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

const ARG: &str = "--steam-helper";
/// The helper's exit codes: it could not connect, or there is no Steam on
/// this computer. It has said why.
const NOT_CONNECTED: i32 = 3;
const NO_STEAM: i32 = 4;
/// Seconds until the next helper after the first, second, ... one ended.
const AGAIN: [u64; 3] = [10, 30, 60];
/// Connections that broke before the game stops trying.
const MAX_BROKEN: u32 = 5;
/// How often the helper reads Steam's messages.
const PUMP: Duration = Duration::from_millis(100);
/// When to try again what Steam refused (it may refuse one for good).
const RETRY: Duration = Duration::from_secs(10);
/// How long Steam may take to send the game's stats.
const STATS: Duration = Duration::from_secs(20);
/// How long the helper may outlive the game (a call can hang).
const LINGER: Duration = Duration::from_secs(3);

/// The game's end: takes achievement ids. Dropping it ends the helper.
pub struct Helper(Sender<String>);

impl Helper {
    pub fn start(app_id: u32) -> std::io::Result<Helper> {
        let (tx, rx) = channel();
        std::thread::Builder::new().name("steam".into()).spawn(move || look_after(app_id, rx))?;
        Ok(Helper(tx))
    }

    /// Hand over an achievement to unlock. False if nobody takes it (there
    /// is no Steam here).
    pub fn unlock(&self, id: &str) -> bool {
        self.0.send(id.to_string()).is_ok()
    }
}

/// Start helpers until the game closes, and give each every id so far.
fn look_after(app_id: u32, rx: Receiver<String>) {
    let mut ids: Vec<String> = Vec::new();
    let mut broken = 0;
    for attempt in 0.. {
        let mut child = match spawn(app_id, attempt) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[steam] could not start the Steam helper: {e}; the game runs without achievements");
                return;
            }
        };
        let Some(status) = feed(&mut child, &mut ids, &rx) else { return };
        let wait = AGAIN[(attempt as usize).min(AGAIN.len() - 1)];
        match status.code() {
            Some(NO_STEAM) => return,
            Some(NOT_CONNECTED) => {}
            _ => {
                broken += 1;
                if broken == MAX_BROKEN {
                    eprintln!("[steam] the connection to Steam broke again ({status}); no more achievements are sent until the game is restarted");
                    return;
                }
                eprintln!("[steam] the connection to Steam broke ({status}); trying again in {wait} s");
            }
        }
        let until = Instant::now() + Duration::from_secs(wait);
        loop {
            match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(id) => add(&mut ids, id),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            };
        }
    }
}

fn spawn(app_id: u32, attempt: u32) -> std::io::Result<Child> {
    let exe = std::env::current_exe()?;
    let id = app_id.to_string();
    // the client takes the process for the game named here. Steam may have
    // set them already, but to the number of a shortcut if the player added
    // this program as a non-Steam game: then it connects, and refuses every
    // achievement
    let names = ["SteamAppId", "SteamGameId"];
    let mut cmd = match flatpak::running_steam() {
        Some(pid) => {
            let mut c = flatpak::command(&exe, pid);
            c.args(names.map(|n| format!("--env={n}={id}"))).arg(flatpak::STEAM);
            c
        }
        None => {
            let mut c = Command::new(&exe);
            c.envs(names.map(|n| (n, &id)));
            c
        }
    };
    cmd.args([ARG, &id, &attempt.to_string()]).stdin(Stdio::piped()).stdout(Stdio::null()).spawn()
}

/// Steam from Flatpak.
#[cfg(target_os = "linux")]
mod flatpak {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    pub const STEAM: &str = "com.valvesoftware.Steam";

    /// Whether this player has Steam from Flatpak (it made its folder).
    pub fn has_steam() -> bool {
        std::env::var_os("HOME").is_some_and(|h| PathBuf::from(h).join(".var/app").join(STEAM).is_dir())
    }

    /// The first process inside the running Steam's sandbox.
    pub fn running_steam() -> Option<u32> {
        if !has_steam() {
            return None;
        }
        let out = Command::new("flatpak").args(["ps", "--columns=application,child-pid"]).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let mut words = l.split_whitespace();
                (words.next()? == STEAM).then(|| words.next()?.parse().ok().filter(|&p| p > 0))?
            })
            // (a helper is listed too)
            .find(|pid| !std::fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| String::from_utf8_lossy(&c).contains(super::ARG)))
    }

    /// Run `exe` in a sandbox like Steam's that shares its process ids (the
    /// shared memory and the network are shared by all of an application's).
    /// Options may follow, then the application's name.
    pub fn command(exe: &Path, steam: u32) -> Command {
        let mut c = Command::new("flatpak");
        c.args(["run", "--parent-share-pids", &format!("--parent-pid={steam}")]);
        // (the sandbox sees only some folders; ":" begins an option there)
        if let Some(dir) = exe.parent() {
            let dir = dir.to_string_lossy().replace('\\', "\\\\").replace(':', "\\:");
            c.arg(format!("--filesystem={dir}:ro"));
        }
        c.arg(format!("--command={}", exe.display()));
        c
    }
}

#[cfg(not(target_os = "linux"))]
mod flatpak {
    use std::path::Path;
    use std::process::Command;

    pub const STEAM: &str = "";

    pub fn has_steam() -> bool {
        false
    }

    pub fn running_steam() -> Option<u32> {
        None
    }

    pub fn command(exe: &Path, _: u32) -> Command {
        Command::new(exe)
    }
}

/// Write the ids to the helper until it ends. None if the game closed.
fn feed(child: &mut Child, ids: &mut Vec<String>, rx: &Receiver<String>) -> Option<ExitStatus> {
    let mut input = child.stdin.take()?;
    // (a write to a helper that is gone fails; the next one gets them all)
    let _ = input.write_all(ids.iter().map(|i| format!("{i}\n")).collect::<String>().as_bytes());
    loop {
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(id) => {
                let line = format!("{id}\n");
                if add(ids, id) {
                    let _ = input.write_all(line.as_bytes());
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some(status) = child.try_wait().ok()? {
                    return Some(status);
                }
            }
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    }
}

/// Add an id to the list, unless it is there.
fn add(ids: &mut Vec<String>, id: String) -> bool {
    let new = !ids.contains(&id);
    if new {
        ids.push(id);
    }
    new
}

/// Call first in `main`: if this process was started as the helper, be the
/// helper and never return.
pub fn run_if_asked() {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some(ARG) {
        return;
    }
    let mut number = || args.next().and_then(|a| a.parse().ok());
    let Some(app_id) = number() else { std::process::exit(2) };
    std::process::exit(run(app_id, number().unwrap_or(0)));
}

fn run(app_id: u32, attempt: u32) -> i32 {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(id) = line else { break };
            if tx.send(id).is_err() {
                break;
            }
        }
        drop(tx);
        std::thread::sleep(LINGER);
        std::process::exit(0);
    });
    // the same trouble is reported once, not every minute
    let report = |msg: String| {
        if attempt == 0 {
            eprintln!("[steam] {msg}");
        }
    };
    let mut steam = match connect(app_id, attempt) {
        Ok(Some(s)) => s,
        Ok(None) => {
            report("Steam is not installed (no Steam client library found); the game runs without achievements".into());
            return NO_STEAM;
        }
        Err(e) => {
            report(format!("not connected: {e}; the game keeps trying, and runs without achievements until then"));
            return NOT_CONNECTED;
        }
    };
    let connected = Instant::now();
    let mut pending: Vec<String> = Vec::new();
    let mut retry_at: Option<Instant> = None;
    let mut checked = false;
    let mut open = true;
    while open {
        match rx.recv_timeout(PUMP) {
            Ok(id) => {
                // a loaded save sends all of its achievements at once: wait
                // for the rest of them, to store them together
                std::thread::sleep(PUMP);
                for id in std::iter::once(id).chain(rx.try_iter()) {
                    if !pending.contains(&id) {
                        pending.push(id);
                        retry_at = None;
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => open = false,
        }
        steam.pump();
        if !steam.stats_ready() {
            if connected.elapsed() > STATS {
                let why = steam.stats_error().map_or("no answer".into(), |r| format!("error {r}"));
                report(format!("Steam does not give this game's achievements ({why}); is this the account that owns the game? The game keeps trying"));
                return NOT_CONNECTED;
            }
            continue;
        }
        if !checked {
            checked = true;
            check(&mut steam);
        }
        if pending.is_empty() || (open && retry_at.is_some_and(|t| Instant::now() < t)) {
            continue;
        }
        send(&mut steam, &mut pending);
        retry_at = (!pending.is_empty()).then(|| Instant::now() + RETRY);
    }
    0
}

/// Connect through the first Steam installation that works. After a broken
/// connection the next attempt begins with another one: a library left over
/// from an old installation may not get along with the Steam that runs.
/// None if there is no Steam.
fn connect(app_id: u32, attempt: u32) -> Result<Option<Steam>, String> {
    if crate::log::env_flag!("GCCS_NO_STEAM") {
        return Ok(None);
    }
    let mut libs = steamclient::installed();
    if libs.is_empty() {
        // (the player may start it later)
        return if flatpak::has_steam() { Err("Steam is not running".into()) } else { Ok(None) };
    }
    let n = libs.len();
    libs.rotate_left(attempt as usize % n);
    let mut errors = Vec::new();
    for lib in &libs {
        match Steam::connect(app_id, lib) {
            Ok(s) => {
                eprintln!("[steam] connected (app {app_id}, {})", lib.display());
                return Ok(Some(s));
            }
            Err(e) => errors.push(if n > 1 { format!("{e} ({})", lib.display()) } else { e }),
        }
    }
    Err(errors.join("; "))
}

/// Unlock what the player does not have yet, and store it all in one go
/// (each store is an upload to Steam's servers). What Steam refuses stays
/// in the list.
fn send(steam: &mut Steam, pending: &mut Vec<String>) {
    let mut sent = Vec::new();
    pending.retain(|id| {
        if steam.achievement(id) == Some(true) {
            return false;
        }
        let ok = steam.set_achievement(id);
        if ok {
            sent.push(id.clone());
        }
        !ok
    });
    if sent.is_empty() {
        return;
    }
    if steam.store() {
        eprintln!("[steam] achievements sent: {}", sent.join(", "));
    } else {
        eprintln!("[steam] Steam did not store the achievements (they are sent again when the game is restarted and the save is loaded)");
    }
}

/// GCCS_STEAM_CHECK and GCCS_STEAM_UNLOCK (see `flash::steam`).
fn check(steam: &mut Steam) {
    if let Ok(ids) = std::env::var("GCCS_STEAM_CHECK") {
        for id in ids.split(',').map(str::trim).filter(|i| !i.is_empty()) {
            eprintln!("[steam] {id}: {:?}", steam.achievement(id));
        }
    }
    if let Ok(id) = std::env::var("GCCS_STEAM_UNLOCK") {
        let ok = steam.set_achievement(id.trim()) && steam.store();
        eprintln!("[steam] unlock {id}: {}", if ok { "accepted" } else { "refused" });
    }
}
