//! Monster slabs: everything one monster is made of in one place.
//!
//! A monster is its object and some fifty small blocks (arrays, their
//! elements, ENumbers...) that the game reads every frame, several times,
//! in an order that has nothing to do with where the blocks were put. Made
//! by the general allocator they end up scattered among everything else,
//! and each one is a cache miss. Here, while a monster is being made
//! (`enter`/`leave`, game thread only), small blocks are handed out one
//! after the other from a 2 MiB slab, so a monster takes a few dozen
//! consecutive lines, which the hardware prefetches together, and monsters
//! made one after the other lie in that order (the order the game goes
//! through them in).
//!
//! The slabs come from one reserved address range, so a block is known to
//! be ours by its address alone. Each slab counts its live blocks; freed
//! blocks are not reused one by one, but a slab whose blocks are all freed
//! is given back to the system and taken again later. A block that grows
//! (`realloc`) moves to the general allocator.
//!
//! GCCS_NO_REGION=1: off.

use std::cell::Cell;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// A huge page: giving one back splits none. (Small slabs, 64 KiB, were
/// much slower: every slab starts with the same layout at the same
/// alignment, so the same fields of many monsters compete for the same
/// cache sets.)
const SLAB: usize = 2 << 20;
const RANGE: usize = 16 << 30;
const SLABS: usize = RANGE / SLAB;

/// The reserved range ([BASE, BASE + RANGE)); 0 until set up.
static BASE: AtomicUsize = AtomicUsize::new(0);
/// live blocks of each slab (the slab being filled holds one more)
static LIVE: [AtomicU32; SLABS] = [const { AtomicU32::new(0) }; SLABS];
/// free slabs below HIGH, a bit each
static FREE: [AtomicU64; SLABS / 64] = [const { AtomicU64::new(0) }; SLABS / 64];
/// how many of them hold memory still
static IDLE: AtomicUsize = AtomicUsize::new(0);
/// slabs taken from the range so far
static mut HIGH: usize = 0;
/// where the search for a free slab starts (game thread only)
static mut NEXT: usize = 0;

thread_local! {
    static DEPTH: Cell<u32> = const { Cell::new(0) };
}
/// the slab being filled (game thread only): index and next free offset
static mut CUR: Option<(usize, usize)> = None;

/// Reserve the range (once, at start).
pub fn init() {
    if std::env::var_os("GCCS_NO_REGION").is_some() {
        return;
    }
    if let Some(p) = os::reserve(RANGE) {
        BASE.store(p, Ordering::Release);
    }
}

/// Blocks made from now until the matching `leave`, on this thread, go to
/// the slabs. Only the game thread calls this.
#[inline]
pub fn enter() {
    if BASE.load(Ordering::Relaxed) != 0 {
        DEPTH.with(|d| d.set(d.get() + 1));
    }
}

#[inline]
pub fn leave() {
    if BASE.load(Ordering::Relaxed) != 0 {
        DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

/// Whether a block of `l` is to be made here.
#[inline(always)]
pub fn wants(l: std::alloc::Layout) -> bool {
    l.size() <= 4096 && l.align() <= 64 && l.size() > 0 && BASE.load(Ordering::Relaxed) != 0 && DEPTH.with(|d| d.get()) > 0
}

/// Whether `p` is a block of ours.
#[inline(always)]
pub fn owns(p: *mut u8) -> bool {
    let b = BASE.load(Ordering::Relaxed);
    (p as usize).wrapping_sub(b) < RANGE && b != 0
}

/// A block (null when the range is used up: the caller makes it elsewhere).
pub unsafe fn alloc(l: std::alloc::Layout) -> *mut u8 {
    let base = BASE.load(Ordering::Relaxed);
    loop {
        if let Some((i, off)) = CUR {
            let at = (off + l.align() - 1) & !(l.align() - 1);
            if at + l.size() <= SLAB {
                CUR = Some((i, at + l.size()));
                LIVE[i].fetch_add(1, Ordering::Relaxed);
                return (base + i * SLAB + at) as *mut u8;
            }
            // full: let go of it (it goes back once its blocks are freed)
            CUR = None;
            release(i);
        }
        // the next free slab after the last one taken, so monsters made one
        // after the other lie in that order (the game goes through them in
        // that order); new ones only when none is free
        let i = match find_free(NEXT, HIGH).or_else(|| find_free(0, NEXT.min(HIGH))) {
            Some(i) => {
                FREE[i / 64].fetch_and(!(1 << (i % 64)), Ordering::AcqRel);
                IDLE.fetch_sub(1, Ordering::Relaxed);
                i
            }
            None if HIGH < SLABS => {
                HIGH += 1;
                HIGH - 1
            }
            None => return std::ptr::null_mut(),
        };
        NEXT = i + 1;
        if !os::commit(base + i * SLAB, SLAB) {
            IDLE.fetch_add(1, Ordering::Relaxed);
            FREE[i / 64].fetch_or(1 << (i % 64), Ordering::AcqRel);
            return std::ptr::null_mut();
        }
        // the slab being filled counts one more, so it is not given back
        LIVE[i].store(1, Ordering::Relaxed);
        CUR = Some((i, 0));
    }
}

/// Free a block of ours (any thread).
pub unsafe fn dealloc(p: *mut u8) {
    let i = (p as usize - BASE.load(Ordering::Relaxed)) / SLAB;
    release(i);
}

/// The first free slab in [from, to).
fn find_free(from: usize, to: usize) -> Option<usize> {
    let mut i = from;
    while i < to {
        let w = FREE[i / 64].load(Ordering::Acquire) >> (i % 64);
        if w != 0 {
            let k = i + w.trailing_zeros() as usize;
            return (k < to).then_some(k);
        }
        i = (i / 64 + 1) * 64;
    }
    None
}

/// Free slabs kept as they are, for the next monsters (64 MiB); the memory
/// of more is given back.
const KEEP: usize = 32;

fn release(i: usize) {
    if LIVE[i].fetch_sub(1, Ordering::AcqRel) == 1 {
        if IDLE.fetch_add(1, Ordering::Relaxed) >= KEEP {
            os::decommit(BASE.load(Ordering::Relaxed) + i * SLAB, SLAB);
        }
        FREE[i / 64].fetch_or(1 << (i % 64), Ordering::AcqRel);
    }
}

#[cfg(unix)]
mod os {
    extern "C" {
        fn mmap(a: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
        fn madvise(a: *mut u8, len: usize, advice: i32) -> i32;
    }
    const PROT_RW: i32 = 3;
    const MAP_PRIVATE: i32 = 0x02;
    #[cfg(target_os = "linux")]
    const MAP_ANON: i32 = 0x20;
    #[cfg(not(target_os = "linux"))]
    const MAP_ANON: i32 = 0x1000;
    #[cfg(target_os = "linux")]
    const MAP_NORESERVE: i32 = 0x4000;
    #[cfg(not(target_os = "linux"))]
    const MAP_NORESERVE: i32 = 0;
    const MADV_DONTNEED: i32 = 4;

    pub fn reserve(len: usize) -> Option<usize> {
        // pages are made when first written (no commit step on Unix)
        let p = unsafe { mmap(std::ptr::null_mut(), len, PROT_RW, MAP_PRIVATE | MAP_ANON | MAP_NORESERVE, -1, 0) };
        (p as isize != -1 && !p.is_null()).then_some(p as usize)
    }
    pub fn commit(_a: usize, _len: usize) -> bool {
        true
    }
    pub fn decommit(a: usize, len: usize) {
        unsafe { madvise(a as *mut u8, len, MADV_DONTNEED) };
    }
}

#[cfg(windows)]
mod os {
    #[link(name = "kernel32")]
    extern "system" {
        fn VirtualAlloc(a: *mut u8, len: usize, kind: u32, prot: u32) -> *mut u8;
        fn VirtualFree(a: *mut u8, len: usize, kind: u32) -> i32;
    }
    const MEM_COMMIT: u32 = 0x1000;
    const MEM_RESERVE: u32 = 0x2000;
    const MEM_DECOMMIT: u32 = 0x4000;
    const PAGE_NOACCESS: u32 = 0x01;
    const PAGE_READWRITE: u32 = 0x04;

    pub fn reserve(len: usize) -> Option<usize> {
        let p = unsafe { VirtualAlloc(std::ptr::null_mut(), len, MEM_RESERVE, PAGE_NOACCESS) };
        (!p.is_null()).then_some(p as usize)
    }
    pub fn commit(a: usize, len: usize) -> bool {
        !unsafe { VirtualAlloc(a as *mut u8, len, MEM_COMMIT, PAGE_READWRITE) }.is_null()
    }
    pub fn decommit(a: usize, len: usize) {
        unsafe { VirtualFree(a as *mut u8, len, MEM_DECOMMIT) };
    }
}

#[cfg(not(any(unix, windows)))]
mod os {
    pub fn reserve(_len: usize) -> Option<usize> {
        None
    }
    pub fn commit(_a: usize, _len: usize) -> bool {
        false
    }
    pub fn decommit(_a: usize, _len: usize) {}
}

#[cfg(test)]
mod tests {
    #[test]
    fn slabs_fill_free_and_come_back() {
        super::init();
        if super::BASE.load(std::sync::atomic::Ordering::Relaxed) == 0 {
            return;
        }
        super::enter();
        let l = std::alloc::Layout::from_size_align(1000, 8).unwrap();
        assert!(super::wants(l));
        let ps: Vec<*mut u8> = (0..5000).map(|_| unsafe { super::alloc(l) }).collect();
        super::leave();
        assert!(!super::wants(l));
        for (k, &p) in ps.iter().enumerate() {
            assert!(super::owns(p));
            unsafe { std::ptr::write_bytes(p, k as u8, 1000) };
        }
        for (k, &p) in ps.iter().enumerate() {
            assert_eq!(unsafe { *p.add(999) }, k as u8);
        }
        // the first slabs were filled and let go: freeing their blocks gives them back
        for &p in &ps {
            unsafe { super::dealloc(p) };
        }
        assert!(super::IDLE.load(std::sync::atomic::Ordering::Relaxed) >= 2);
    }
}

/// Slabs taken from the range so far and free ones.
pub fn stats() -> String {
    format!("{} slabs of {} KiB taken, {} free", unsafe { HIGH }, SLAB >> 10, IDLE.load(Ordering::Relaxed))
}
