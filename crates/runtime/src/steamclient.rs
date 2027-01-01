//! A connection to the player's installed Steam client, for achievements.
//!
//! The game shipped with a 32-bit `steam_api.dll`, which a 64-bit process
//! cannot load (and which does not exist for Linux). This does what that
//! library does inside: load the client's own `steamclient` library from
//! the Steam installation, ask it for `ISteamClient`, connect to the
//! logged-in user and use `ISteamUserStats`. Nothing is redistributed and
//! the player sets nothing up; without Steam the game runs as before.
//!
//! The interfaces are C++ classes: a method is called through the object's
//! table of virtual functions, with the object as the first argument (the
//! same convention on x86-64 Linux and Windows for these methods, which
//! return only integers and booleans). The slot numbers below are those of
//! the interface versions requested by name, which the client keeps
//! serving unchanged.
//!
//! Only the helper process uses this (see `steamhelper`): the library can end
//! the process it is loaded into.

use std::ffi::{c_char, c_void, CString};
use std::path::{Path, PathBuf};

type Pipe = i32;
type User = i32;

/// Interface versions, and the slots used in their method tables.
const CLIENT_VERSION: &[u8] = b"SteamClient017\0";
const USER_STATS_VERSION: &[u8] = b"STEAMUSERSTATS_INTERFACE_VERSION011\0";
mod slot {
    // ISteamClient
    pub const CREATE_STEAM_PIPE: usize = 0;
    pub const B_RELEASE_STEAM_PIPE: usize = 1;
    pub const CONNECT_TO_GLOBAL_USER: usize = 2;
    pub const RELEASE_USER: usize = 4;
    pub const GET_ISTEAM_USER_STATS: usize = 13;
    // ISteamUserStats
    pub const REQUEST_CURRENT_STATS: usize = 0;
    pub const GET_ACHIEVEMENT: usize = 6;
    pub const SET_ACHIEVEMENT: usize = 7;
    pub const STORE_STATS: usize = 10;
}
/// UserStatsReceived_t
const CB_USER_STATS_RECEIVED: i32 = 1101;

#[repr(C)]
struct CallbackMsg {
    user: i32,
    callback: i32,
    param: *const u8,
    size: i32,
}

type CreateInterface = unsafe extern "C" fn(*const c_char, *mut i32) -> *mut c_void;
type GetCallback = unsafe extern "C" fn(Pipe, *mut CallbackMsg, *mut i32) -> bool;
type FreeLastCallback = unsafe extern "C" fn(Pipe) -> bool;

pub struct Steam {
    client: *mut c_void,
    stats: *mut c_void,
    pipe: Pipe,
    user: User,
    get_callback: Option<GetCallback>,
    free_callback: Option<FreeLastCallback>,
    app_id: u32,
    /// the client has sent this game's stats (needed before setting any)
    stats_ready: bool,
    /// the result it sent instead (an EResult), if it has none
    stats_error: Option<i32>,
}

/// Method `i` of a C++ object.
unsafe fn method(obj: *mut c_void, i: usize) -> *const c_void {
    let vtable = *(obj as *const *const *const c_void);
    *vtable.add(i)
}

macro_rules! call {
    ($obj:expr, $slot:expr, fn($($t:ty),*) -> $r:ty, $($a:expr),*) => {{
        let f: unsafe extern "C" fn(*mut c_void $(, $t)*) -> $r = std::mem::transmute(method($obj, $slot));
        f($obj $(, $a)*)
    }};
}

/// The client libraries of the Steam installations on this computer, the
/// likeliest first.
pub fn installed() -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    for p in sys::candidates() {
        // (several of the usual paths are links to one installation)
        let Ok(p) = std::fs::canonicalize(&p).map(|real| if cfg!(windows) { p } else { real }) else { continue };
        if p.is_file() && !found.contains(&p) {
            found.push(p);
        }
    }
    found
}

impl Steam {
    /// Connect to the running Steam client as the game `app_id` (the
    /// environment names it too, see `steamhelper`) with its library `lib`.
    pub fn connect(app_id: u32, lib: &Path) -> Result<Steam, String> {
        let lib = sys::open(lib).ok_or("the Steam client library does not load")?;
        unsafe {
            let create: CreateInterface = std::mem::transmute(sys::symbol(lib, b"CreateInterface\0").ok_or("no CreateInterface in the Steam client")?);
            let get_callback = sys::symbol(lib, b"Steam_BGetCallback\0").map(|p| std::mem::transmute::<_, GetCallback>(p));
            let free_callback = sys::symbol(lib, b"Steam_FreeLastCallback\0").map(|p| std::mem::transmute::<_, FreeLastCallback>(p));
            let client = create(CLIENT_VERSION.as_ptr() as *const c_char, std::ptr::null_mut());
            if client.is_null() {
                return Err("the Steam client offers no ISteamClient".into());
            }
            let pipe = call!(client, slot::CREATE_STEAM_PIPE, fn() -> Pipe,);
            if pipe == 0 {
                return Err("Steam is not running".into());
            }
            let user = call!(client, slot::CONNECT_TO_GLOBAL_USER, fn(Pipe) -> User, pipe);
            if user == 0 {
                call!(client, slot::B_RELEASE_STEAM_PIPE, fn(Pipe) -> bool, pipe);
                return Err("no Steam user is logged in".into());
            }
            let stats = call!(client, slot::GET_ISTEAM_USER_STATS, fn(User, Pipe, *const c_char) -> *mut c_void, user, pipe, USER_STATS_VERSION.as_ptr() as *const c_char);
            if stats.is_null() {
                call!(client, slot::RELEASE_USER, fn(Pipe, User) -> (), pipe, user);
                call!(client, slot::B_RELEASE_STEAM_PIPE, fn(Pipe) -> bool, pipe);
                return Err("the Steam client offers no ISteamUserStats".into());
            }
            let mut s = Steam { client, stats, pipe, user, get_callback, free_callback, app_id, stats_ready: false, stats_error: None };
            call!(s.stats, slot::REQUEST_CURRENT_STATS, fn() -> bool,);
            s.pump();
            Ok(s)
        }
    }

    /// Read the client's messages for this game (call regularly).
    pub fn pump(&mut self) {
        let (Some(get), Some(free)) = (self.get_callback, self.free_callback) else {
            self.stats_ready = true;
            return;
        };
        let mut msg = CallbackMsg { user: 0, callback: 0, param: std::ptr::null(), size: 0 };
        let mut call_handle = 0i32;
        for _ in 0..256 {
            if !unsafe { get(self.pipe, &mut msg, &mut call_handle) } {
                break;
            }
            // UserStatsReceived_t { u64 game id; i32 result; u64 user }
            if msg.callback == CB_USER_STATS_RECEIVED && !msg.param.is_null() && msg.size >= 12 {
                let game = unsafe { std::ptr::read_unaligned(msg.param as *const u64) };
                let result = unsafe { std::ptr::read_unaligned(msg.param.add(8) as *const i32) };
                if (game & 0xFF_FFFF) as u32 == self.app_id {
                    if result == 1 {
                        self.stats_ready = true;
                    } else {
                        self.stats_error = Some(result);
                    }
                }
            }
            unsafe { free(self.pipe) };
        }
    }

    pub fn stats_ready(&self) -> bool {
        self.stats_ready
    }

    pub fn stats_error(&self) -> Option<i32> {
        self.stats_error
    }

    /// Whether the player has the achievement (None: not known yet).
    pub fn achievement(&self, id: &str) -> Option<bool> {
        let name = CString::new(id).ok()?;
        let mut got = false;
        let ok = unsafe { call!(self.stats, slot::GET_ACHIEVEMENT, fn(*const c_char, *mut bool) -> bool, name.as_ptr(), &mut got) };
        ok.then_some(got)
    }

    /// Unlock an achievement; `store` sends it. False if the client refused
    /// (its stats for the game have not arrived yet, or no such achievement).
    pub fn set_achievement(&mut self, id: &str) -> bool {
        let Ok(name) = CString::new(id) else { return false };
        unsafe { call!(self.stats, slot::SET_ACHIEVEMENT, fn(*const c_char) -> bool, name.as_ptr()) }
    }

    /// Send the unlocked achievements to Steam's servers.
    pub fn store(&mut self) -> bool {
        unsafe { call!(self.stats, slot::STORE_STATS, fn() -> bool,) }
    }
}

impl Drop for Steam {
    fn drop(&mut self) {
        unsafe {
            call!(self.client, slot::RELEASE_USER, fn(Pipe, User) -> (), self.pipe, self.user);
            call!(self.client, slot::B_RELEASE_STEAM_PIPE, fn(Pipe) -> bool, self.pipe);
        }
    }
}

#[cfg(unix)]
mod sys {
    use std::ffi::{c_char, c_int, c_void, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    #[link(name = "dl")]
    extern "C" {
        fn dlopen(file: *const c_char, mode: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
    }
    const RTLD_NOW: c_int = 2;

    pub fn candidates() -> Vec<PathBuf> {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        [
            // (Steam points this link at itself when it starts)
            ".steam/sdk64",
            ".steam/steam/linux64",
            ".local/share/Steam/linux64",
            ".steam/debian-installation/linux64",
            // (not Flatpak's: see `steamhelper::flatpak`)
            "snap/steam/common/.local/share/Steam/linux64",
        ]
        .iter()
        .map(|d| home.join(d).join("steamclient.so"))
        .collect()
    }

    pub fn open(lib: &Path) -> Option<*mut c_void> {
        let c = CString::new(lib.as_os_str().as_bytes()).ok()?;
        let h = unsafe { dlopen(c.as_ptr(), RTLD_NOW) };
        (!h.is_null()).then_some(h)
    }

    pub fn symbol(lib: *mut c_void, name: &[u8]) -> Option<*mut c_void> {
        let p = unsafe { dlsym(lib, name.as_ptr() as *const c_char) };
        (!p.is_null()).then_some(p)
    }
}

#[cfg(windows)]
mod sys {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
    const HKEY_LOCAL_MACHINE: isize = 0x8000_0002u32 as i32 as isize;
    const RRF_RT_REG_SZ: u32 = 0x2;
    const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x8;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegGetValueW(key: isize, sub: *const u16, value: *const u16, flags: u32, ty: *mut u32, data: *mut c_void, len: *mut u32) -> i32;
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn reg(key: isize, sub: &str, value: &str) -> Option<PathBuf> {
        let mut buf = vec![0u16; 1024];
        let mut len = (buf.len() * 2) as u32;
        let r = unsafe { RegGetValueW(key, wide(sub).as_ptr(), wide(value).as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr() as *mut c_void, &mut len) };
        if r != 0 {
            return None;
        }
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(PathBuf::from(String::from_utf16_lossy(&buf[..n])))
    }

    pub fn candidates() -> Vec<PathBuf> {
        [
            reg(HKEY_CURRENT_USER, "Software\\Valve\\Steam", "SteamPath"),
            reg(HKEY_LOCAL_MACHINE, "SOFTWARE\\WOW6432Node\\Valve\\Steam", "InstallPath"),
            reg(HKEY_LOCAL_MACHINE, "SOFTWARE\\Valve\\Steam", "InstallPath"),
        ]
        .into_iter()
        .flatten()
        .map(|d| d.join("steamclient64.dll"))
        .collect()
    }

    pub fn open(lib: &Path) -> Option<*mut c_void> {
        let w: Vec<u16> = lib.as_os_str().encode_wide().chain(Some(0)).collect();
        // its own folder holds the libraries it needs
        let h = unsafe { LoadLibraryExW(w.as_ptr(), std::ptr::null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH) };
        (!h.is_null()).then_some(h)
    }

    pub fn symbol(lib: *mut c_void, name: &[u8]) -> Option<*mut c_void> {
        let p = unsafe { GetProcAddress(lib, name.as_ptr()) };
        (!p.is_null()).then_some(p)
    }
}
