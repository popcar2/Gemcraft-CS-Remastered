//! The size of the largest screen, in physical pixels, and of the memory.
//!
//! High-resolution bitmap copies are made once, when the game draws into a
//! bitmap, and cannot be redrawn later. Making them for the window's size
//! at that moment left them too coarse after the window was enlarged or
//! made fullscreen, so they are made for the largest screen instead.

/// (width, height) of the largest connected screen, if it can be found.
pub fn largest() -> Option<(u32, u32)> {
    imp::largest()
}

/// The computer's memory in MiB, if it can be found.
pub fn memory_mb() -> Option<usize> {
    imp::memory_mb()
}

#[cfg(target_os = "linux")]
mod imp {
    /// "MemTotal:       15520768 kB"
    pub fn memory_mb() -> Option<usize> {
        let s = std::fs::read_to_string("/proc/meminfo").ok()?;
        let kb = s.lines().find_map(|l| l.strip_prefix("MemTotal:"))?.split_whitespace().next()?;
        Some(kb.parse::<usize>().ok()? / 1024)
    }

    /// The preferred (first) mode of every connected DRM connector. This
    /// works the same under X11 and Wayland, before any window exists.
    pub fn largest() -> Option<(u32, u32)> {
        let mut best: Option<(u32, u32)> = None;
        for e in std::fs::read_dir("/sys/class/drm").ok()?.flatten() {
            let p = e.path();
            let connected = std::fs::read_to_string(p.join("status")).is_ok_and(|s| s.trim() == "connected");
            if !connected {
                continue;
            }
            let Ok(modes) = std::fs::read_to_string(p.join("modes")) else { continue };
            let Some((w, h)) = modes.lines().next().and_then(parse) else { continue };
            if best.is_none_or(|(bw, bh)| w as u64 * h as u64 > bw as u64 * bh as u64) {
                best = Some((w, h));
            }
        }
        best
    }

    /// "2560x1440" (sometimes with a suffix such as "i").
    fn parse(s: &str) -> Option<(u32, u32)> {
        let (w, h) = s.trim().split_once('x')?;
        let h: String = h.chars().take_while(|c| c.is_ascii_digit()).collect();
        Some((w.parse().ok()?, h.parse().ok()?))
    }

    #[cfg(test)]
    #[test]
    fn parses_modes() {
        assert_eq!(parse("2560x1440\n"), Some((2560, 1440)));
        assert_eq!(parse("1920x1080i"), Some((1920, 1080)));
        assert_eq!(parse("junk"), None);
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;

    #[link(name = "user32")]
    extern "system" {
        fn GetDC(hwnd: *mut c_void) -> *mut c_void;
        fn ReleaseDC(hwnd: *mut c_void, hdc: *mut c_void) -> i32;
    }
    #[link(name = "gdi32")]
    extern "system" {
        fn GetDeviceCaps(hdc: *mut c_void, index: i32) -> i32;
    }
    /// MEMORYSTATUSEX
    #[repr(C)]
    #[derive(Default)]
    struct MemoryStatus {
        length: u32,
        load: u32,
        total: u64,
        others: [u64; 6],
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalMemoryStatusEx(status: *mut MemoryStatus) -> i32;
    }

    pub fn memory_mb() -> Option<usize> {
        let mut s = MemoryStatus { length: std::mem::size_of::<MemoryStatus>() as u32, ..Default::default() };
        (unsafe { GlobalMemoryStatusEx(&mut s) } != 0).then_some((s.total >> 20) as usize)
    }

    const DESKTOPVERTRES: i32 = 117;
    const DESKTOPHORZRES: i32 = 118;

    /// The primary screen's physical resolution (unaffected by display
    /// scaling, unlike GetSystemMetrics in a program not marked DPI aware).
    pub fn largest() -> Option<(u32, u32)> {
        unsafe {
            let dc = GetDC(std::ptr::null_mut());
            if dc.is_null() {
                return None;
            }
            let (w, h) = (GetDeviceCaps(dc, DESKTOPHORZRES), GetDeviceCaps(dc, DESKTOPVERTRES));
            ReleaseDC(std::ptr::null_mut(), dc);
            (w > 0 && h > 0).then_some((w as u32, h as u32))
        }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod imp {
    pub fn largest() -> Option<(u32, u32)> {
        None
    }
    pub fn memory_mb() -> Option<usize> {
        None
    }
}
