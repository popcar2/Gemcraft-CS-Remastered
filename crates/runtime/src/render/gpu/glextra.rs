//! OpenGL functions miniquad does not bind, from the system's GL library.

use std::sync::OnceLock;

type CopyTexSubImage2D = unsafe extern "system" fn(u32, i32, i32, i32, i32, i32, i32, i32);

/// glCopyTexSubImage2D (OpenGL 1.1: the GL library exports it itself).
pub fn copy_tex_sub_image_2d() -> Option<CopyTexSubImage2D> {
    static F: OnceLock<Option<CopyTexSubImage2D>> = OnceLock::new();
    *F.get_or_init(|| {
        let p = sys::symbol(b"glCopyTexSubImage2D\0")?;
        // the symbol is the function of that signature
        Some(unsafe { std::mem::transmute::<*mut std::ffi::c_void, CopyTexSubImage2D>(p) })
    })
}

/// A function of the system's GL library (a zero-terminated name).
pub fn symbol(name: &[u8]) -> Option<*mut std::ffi::c_void> {
    debug_assert!(name.ends_with(&[0]));
    sys::symbol(name)
}

#[cfg(unix)]
mod sys {
    use std::ffi::{c_char, c_int, c_void};

    #[link(name = "dl")]
    extern "C" {
        fn dlopen(file: *const c_char, mode: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
    }
    const RTLD_NOW: c_int = 2;

    pub fn symbol(name: &[u8]) -> Option<*mut c_void> {
        for lib in [&b"libGL.so.1\0"[..], b"libGL.so\0", b"libOpenGL.so.0\0", b"libEGL.so.1\0"] {
            let h = unsafe { dlopen(lib.as_ptr() as *const c_char, RTLD_NOW) };
            if h.is_null() {
                continue;
            }
            let p = unsafe { dlsym(h, name.as_ptr() as *const c_char) };
            if !p.is_null() {
                return Some(p);
            }
        }
        None
    }
}

#[cfg(windows)]
mod sys {
    use std::ffi::c_void;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryA(name: *const u8) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
    }

    pub fn symbol(name: &[u8]) -> Option<*mut c_void> {
        let h = unsafe { LoadLibraryA(b"opengl32.dll\0".as_ptr()) };
        if h.is_null() {
            return None;
        }
        let p = unsafe { GetProcAddress(h, name.as_ptr()) };
        (!p.is_null()).then_some(p)
    }
}
