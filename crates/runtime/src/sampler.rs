//! GCCS_SAMPLE=FILE (Linux, headless): a small sampling profiler for when
//! `perf` is not allowed. From game frame GCCS_SAMPLE_FROM (default 0) a
//! thread interrupts the game thread about every 0.5 ms; the signal handler
//! notes the interrupted address and the return addresses of the frame
//! pointer chain (translated code keeps frame pointers; Rust code does not,
//! so its callers are only seen through the translated frames above it).
//! At the end FILE gets one line per sample (hex addresses, innermost
//! first; the second is the word at the stack pointer, top bit set) after the process's memory map; scripts/sample_report.py names
//! them with /tmp/perf-PID.map (GCCS_PERF_MAP=1) and the binary's symbols.

#[cfg(target_os = "linux")]
mod imp {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const DEPTH: usize = 24;
    const CAP: usize = 1 << 23;
    static mut BUF: Vec<u64> = Vec::new();
    static LEN: AtomicUsize = AtomicUsize::new(0);
    static RUN: AtomicBool = AtomicBool::new(false);
    static mut STACK: (u64, u64) = (0, 0);

    #[repr(C)]
    struct SigAction {
        handler: usize,
        mask: [u64; 16],
        flags: i32,
        restorer: usize,
    }
    extern "C" {
        fn sigaction(sig: i32, act: *const SigAction, old: *mut SigAction) -> i32;
        fn syscall(n: i64, ...) -> i64;
        fn getpid() -> i32;
    }
    const SIGPROF: i32 = 27;
    const SA_SIGINFO: i32 = 4;
    const SA_RESTART: i32 = 0x1000_0000;
    const SYS_GETTID: i64 = 186;
    const SYS_TGKILL: i64 = 234;

    unsafe extern "C" fn on_signal(_sig: i32, _info: *mut u8, uc: *mut u8) {
        // ucontext_t: uc_mcontext.gregs at 40; RBP = 10, RIP = 16
        let g = uc.add(40) as *const u64;
        let rip = *g.add(16);
        let mut rbp = *g.add(10);
        let rsp = *g.add(15);
        let at = LEN.load(Ordering::Relaxed);
        if at + DEPTH + 1 > CAP {
            return;
        }
        let buf = (*std::ptr::addr_of_mut!(BUF)).as_mut_ptr();
        let (lo, hi) = STACK;
        let mut n = 0;
        *buf.add(at + 1 + n) = rip;
        n += 1;
        // the word at the stack pointer (a leaf function's return address),
        // marked with the top bit
        let top = if rsp >= lo && rsp + 8 <= hi && rsp & 7 == 0 { *(rsp as *const u64) } else { 0 };
        *buf.add(at + 1 + n) = top | 1 << 63;
        n += 1;
        while n < DEPTH && rbp >= lo && rbp + 16 <= hi && rbp & 7 == 0 {
            let ret = *((rbp + 8) as *const u64);
            let next = *(rbp as *const u64);
            if ret < 0x1000 {
                break;
            }
            *buf.add(at + 1 + n) = ret;
            n += 1;
            if next <= rbp {
                break;
            }
            rbp = next;
        }
        *buf.add(at) = n as u64;
        LEN.store(at + 1 + n, Ordering::Relaxed);
    }

    pub fn frame(i: u32) {
        static STARTED: AtomicBool = AtomicBool::new(false);
        if std::env::var_os("GCCS_SAMPLE").is_none() || STARTED.load(Ordering::Relaxed) {
            return;
        }
        let from: u32 = std::env::var("GCCS_SAMPLE_FROM").ok().and_then(|s| s.parse().ok()).unwrap_or(0);
        if i < from {
            return;
        }
        STARTED.store(true, Ordering::Relaxed);
        unsafe {
            *std::ptr::addr_of_mut!(BUF) = vec![0; CAP];
            // this thread's stack: from here up to its top (main thread: 8 MB)
            let here = &i as *const u32 as u64;
            STACK = (here.saturating_sub(64 << 20), here + (8 << 20));
            let act = SigAction { handler: on_signal as *const () as usize, mask: [0; 16], flags: SA_SIGINFO | SA_RESTART, restorer: 0 };
            sigaction(SIGPROF, &act, std::ptr::null_mut());
            let pid = getpid() as i64;
            let tid = syscall(SYS_GETTID);
            RUN.store(true, Ordering::Relaxed);
            std::thread::spawn(move || {
                while RUN.load(Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_micros(500));
                    syscall(SYS_TGKILL, pid, tid, SIGPROF as i64);
                }
            });
        }
    }

    pub fn finish() {
        let Some(path) = std::env::var_os("GCCS_SAMPLE") else { return };
        if !RUN.swap(false, Ordering::Relaxed) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
        use std::fmt::Write;
        let mut out = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
        out += "--\n";
        let len = LEN.load(Ordering::Relaxed);
        let buf = unsafe { &*std::ptr::addr_of!(BUF) };
        let mut k = 0;
        while k < len {
            let n = buf[k] as usize;
            for (j, a) in buf[k + 1..k + 1 + n].iter().enumerate() {
                let _ = write!(out, "{}{a:x}", if j > 0 { " " } else { "" });
            }
            out.push('\n');
            k += 1 + n;
        }
        let _ = std::fs::write(path, out);
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    pub fn frame(_i: u32) {}
    pub fn finish() {}
}

pub use imp::{finish, frame};
