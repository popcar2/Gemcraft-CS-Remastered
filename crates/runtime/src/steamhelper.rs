//! The process that talks to Steam for the game.
//!
//! Steam's client library ends the process it lives in when its connection
//! to Steam breaks ("fatal stalled cross-thread pipe ... Fatal assert;
//! application exiting": Steam closed, restarted or crashed in the middle
//! of a call), and a call waits up to three minutes for a Steam that hangs.
//! Neither can be caught or cut short from inside. So the library is never
//! loaded into the game: the game starts this same program once more with
//! `--steam-helper APPID`, and only that process connects. If it dies, the
//! game goes on without achievements.
//!
//! The game writes achievement ids to the helper's standard input, one a
//! line, and never waits for an answer. The end of the input (the game
//! closed or crashed) ends the helper.

use crate::steamclient::Steam;
use std::io::{BufRead, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, RecvTimeoutError};
use std::time::{Duration, Instant};

const ARG: &str = "--steam-helper";
/// The helper's exit code when it could not connect (it has said why).
const NOT_CONNECTED: i32 = 3;
/// How often the helper reads Steam's messages.
const PUMP: Duration = Duration::from_millis(100);
/// When to try again what Steam refused (it may refuse one for good).
const RETRY: Duration = Duration::from_secs(10);
/// How long the helper may outlive the game (a call can hang).
const LINGER: Duration = Duration::from_secs(3);

/// The game's end of the helper.
pub struct Helper {
    child: Child,
    input: Option<ChildStdin>,
}

impl Helper {
    pub fn start(app_id: u32) -> std::io::Result<Helper> {
        let mut cmd = Command::new(std::env::current_exe()?);
        cmd.arg(ARG).arg(app_id.to_string()).stdin(Stdio::piped()).stdout(Stdio::null());
        // the client identifies the game by these, as steam_api sets them
        // (Steam sets them itself when it starts the game)
        for name in ["SteamAppId", "SteamGameId"] {
            if std::env::var_os(name).is_none() {
                cmd.env(name, app_id.to_string());
            }
        }
        let mut child = cmd.spawn()?;
        let input = child.stdin.take();
        Ok(Helper { child, input })
    }

    /// Hand an achievement to the helper. False if it is gone.
    pub fn unlock(&mut self, id: &str) -> bool {
        // (one write a line; the pipe holds far more than every id at once)
        self.input.as_mut().is_some_and(|i| i.write_all(format!("{id}\n").as_bytes()).is_ok())
    }

    /// Whether the helper has ended, after saying so if it was not expected.
    pub fn ended(&mut self) -> bool {
        match self.child.try_wait() {
            Ok(None) => false,
            Ok(Some(s)) => {
                if s.code() != Some(NOT_CONNECTED) {
                    eprintln!("[steam] the connection to Steam broke ({s}); the game goes on without achievements (Steam gets them when the save is loaded with Steam running)");
                }
                true
            }
            Err(_) => true,
        }
    }
}

/// Call first in `main`: if this process was started as the helper, be the
/// helper and never return.
pub fn run_if_asked() {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some(ARG) {
        return;
    }
    let Some(app_id) = args.next().and_then(|a| a.parse().ok()) else { std::process::exit(2) };
    std::process::exit(run(app_id));
}

fn run(app_id: u32) -> i32 {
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
    let mut steam = match Steam::connect(app_id) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[steam] not connected: {e}; the game runs without achievements");
            return NOT_CONNECTED;
        }
    };
    eprintln!("[steam] connected (app {app_id})");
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
        eprintln!("[steam] Steam did not store the achievements (they are sent again when the save is loaded)");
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
