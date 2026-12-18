//! Where messages go on Windows.
//!
//! The Windows exe is a GUI program (`windows_subsystem = "windows"` in
//! main.rs), so starting it by double click opens no console window. When it
//! is started from a console (cmd, PowerShell, a terminal), it attaches to
//! that console so log lines and `--help` still show there. Output that the
//! starter redirected (to a file or pipe) is left as it is.
//!
//! Errors that stop the program at start also go to a message box when there
//! is nowhere else to show them.
//!
//! Elsewhere both functions only print.

/// Call first in `main`.
pub fn init() {
    #[cfg(windows)]
    sys::attach();
}

/// Report an error that stops the program.
pub fn error(msg: &str) {
    eprintln!("error: {msg}");
    #[cfg(windows)]
    if !sys::has_output() {
        sys::message_box(msg);
    }
}

#[cfg(windows)]
mod sys {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};

    type Handle = *mut c_void;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(which: u32) -> Handle;
        fn SetStdHandle(which: u32, h: Handle) -> i32;
        fn AttachConsole(pid: u32) -> i32;
        fn CreateFileW(name: *const u16, access: u32, share: u32, sec: *mut c_void, disposition: u32, flags: u32, template: Handle) -> Handle;
    }
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(wnd: Handle, text: *const u16, caption: *const u16, kind: u32) -> i32;
    }

    const STD_OUTPUT: u32 = -11i32 as u32;
    const STD_ERROR: u32 = -12i32 as u32;
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    const GENERIC_READ_WRITE: u32 = 0x8000_0000 | 0x4000_0000;
    const FILE_SHARE_READ_WRITE: u32 = 1 | 2;
    const OPEN_EXISTING: u32 = 3;
    const MB_ICONERROR: u32 = 0x10;

    /// stderr goes somewhere (a console or a redirection)
    static OUTPUT: AtomicBool = AtomicBool::new(false);

    fn valid(h: Handle) -> bool {
        !h.is_null() && h as isize != -1
    }

    pub fn attach() {
        unsafe {
            let (out, err) = (GetStdHandle(STD_OUTPUT), GetStdHandle(STD_ERROR));
            if valid(out) && valid(err) {
                // both redirected by whoever started us
                OUTPUT.store(true, Ordering::Relaxed);
                return;
            }
            if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
                // started from Explorer or a shortcut: no console
                OUTPUT.store(valid(err), Ordering::Relaxed);
                return;
            }
            // point the streams that were not redirected at the console
            let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
            let con = CreateFileW(name.as_ptr(), GENERIC_READ_WRITE, FILE_SHARE_READ_WRITE, std::ptr::null_mut(), OPEN_EXISTING, 0, std::ptr::null_mut());
            if valid(con) {
                if !valid(out) {
                    SetStdHandle(STD_OUTPUT, con);
                }
                if !valid(err) {
                    SetStdHandle(STD_ERROR, con);
                }
            }
            OUTPUT.store(valid(GetStdHandle(STD_ERROR)), Ordering::Relaxed);
        }
    }

    pub fn has_output() -> bool {
        OUTPUT.load(Ordering::Relaxed)
    }

    pub fn message_box(msg: &str) {
        let text: Vec<u16> = msg.encode_utf16().chain(Some(0)).collect();
        let caption: Vec<u16> = "Gemcraft-CS-Remastered".encode_utf16().chain(Some(0)).collect();
        unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), MB_ICONERROR) };
    }
}
