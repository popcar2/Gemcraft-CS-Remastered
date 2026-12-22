//! A cheap clock for hot paths (getTimer, profilers).
//!
//! On some machines the system clock is a slow device (HPET: ~1.5 us per
//! read), and the game calls getTimer thousands of times a frame. On x86-64
//! this reads the CPU's time-stamp counter instead, with `rdtscp` so the
//! core is known: counters of different cores can be seconds apart (one
//! reason a kernel falls back to HPET), so each core gets its own offset,
//! measured against the system clock the first time the core is seen in a
//! frame. That is at most one slow read per core per frame, and keeps the
//! clock from drifting. Results of `now_ms` never go backwards.
//!
//! GCCS_SYSTEM_CLOCK=1 uses the system clock everywhere.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

const CORES: usize = 1024;

struct Base {
    at: Instant,
    /// counter ticks per microsecond
    rate: f64,
    tsc: bool,
}

/// Per core: counter minus (microseconds since base * rate), and the frame
/// it was measured in.
static OFF: [AtomicU64; CORES] = [const { AtomicU64::new(0) }; CORES];
static OFF_GEN: [AtomicU32; CORES] = [const { AtomicU32::new(0) }; CORES];
/// Frame counter (starts at 1 so a zero OFF_GEN means "never measured").
static GEN: AtomicU32 = AtomicU32::new(1);
/// The last `now_ms` value handed out, in nanoseconds.
static LAST_NS: AtomicU64 = AtomicU64::new(0);

#[cfg(target_arch = "x86_64")]
#[inline]
fn read() -> (u64, usize) {
    let mut aux = 0u32;
    // SAFETY: rdtscp is available on every x86-64-v2 CPU.
    let t = unsafe { core::arch::x86_64::__rdtscp(&mut aux) };
    // Linux and Windows keep the core number in the low 12 bits
    (t, (aux & 0xFFF) as usize % CORES)
}

#[cfg(not(target_arch = "x86_64"))]
#[inline]
fn read() -> (u64, usize) {
    (0, 0)
}

fn base() -> &'static Base {
    static B: OnceLock<Base> = OnceLock::new();
    B.get_or_init(|| {
        let at = Instant::now();
        if !cfg!(target_arch = "x86_64") || std::env::var_os("GCCS_SYSTEM_CLOCK").is_some() {
            return Base { at, rate: 1000.0, tsc: false };
        }
        // measure the rate over a few milliseconds on one core
        for _ in 0..20 {
            let (t0, c0) = read();
            let i0 = Instant::now();
            let mut i1;
            loop {
                i1 = Instant::now();
                if (i1 - i0).as_micros() >= 4000 {
                    break;
                }
                std::hint::spin_loop();
            }
            let (t1, c1) = read();
            if c0 == c1 && t1 > t0 {
                let rate = (t1 - t0) as f64 / (i1 - i0).as_secs_f64() / 1e6;
                return Base { at, rate, tsc: true };
            }
        }
        Base { at, rate: 1000.0, tsc: false }
    })
}

/// Learn the offset of the core this runs on; the ticks now. The system
/// clock is read between two reads of the counter: a thread interrupted or
/// moved to another core in between would learn a wrong offset for the whole
/// frame, so that is seen and done again.
#[cold]
fn learn(g: u32) -> u64 {
    let b = base();
    let mut best: Option<(u64, u64, usize, f64)> = None;
    for _ in 0..8 {
        let (t0, c0) = read();
        let us = b.at.elapsed().as_secs_f64() * 1e6;
        let (t1, c1) = read();
        let took = t1.wrapping_sub(t0);
        if c0 == c1 && best.is_none_or(|(k, ..)| took < k) {
            best = Some((took, t0.wrapping_add(took / 2), c0, us));
        }
        // (a read of the slowest system clock takes a few microseconds)
        if best.is_some_and(|(k, ..)| (k as f64) < 20.0 * b.rate) {
            break;
        }
    }
    let Some((_, t, c, us)) = best else { return (b.at.elapsed().as_secs_f64() * 1e6 * b.rate) as u64 };
    let now = (us * b.rate) as u64;
    OFF[c].store(t.wrapping_sub(now), Ordering::Relaxed);
    OFF_GEN[c].store(g, Ordering::Relaxed);
    now
}

/// Ticks since the clock started (convert intervals with `ticks_to_ms`).
#[inline]
pub fn ticks() -> u64 {
    let b = base();
    if !b.tsc {
        return b.at.elapsed().as_nanos() as u64;
    }
    let (t, c) = read();
    let g = GEN.load(Ordering::Relaxed);
    if OFF_GEN[c].load(Ordering::Relaxed) != g {
        return learn(g);
    }
    t.wrapping_sub(OFF[c].load(Ordering::Relaxed))
}

pub fn ticks_to_ms(t: u64) -> f64 {
    // a negative interval (offsets measured a frame apart) counts as zero
    if t > u64::MAX / 2 {
        return 0.0;
    }
    t as f64 / base().rate / 1000.0
}

/// Start a new frame: each core re-measures its offset at its next read.
pub fn anchor() {
    base();
    GEN.fetch_add(1, Ordering::Relaxed);
}

/// Milliseconds since the clock started.
pub fn now_ms() -> f64 {
    let ns = (ticks() as f64 / base().rate * 1000.0) as u64;
    let last = LAST_NS.fetch_max(ns, Ordering::Relaxed);
    ns.max(last) as f64 / 1e6
}

#[cfg(test)]
mod tests {
    #[test]
    fn agrees_with_the_system_clock_across_threads() {
        super::anchor();
        let i0 = std::time::Instant::now();
        let t0 = super::now_ms();
        let hs: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(30));
                    // (the clock read between two reads of the system's: the
                    // thread may be interrupted anywhere on a busy machine)
                    let before = i0.elapsed().as_secs_f64() * 1000.0;
                    let ms = super::now_ms() - t0;
                    let after = i0.elapsed().as_secs_f64() * 1000.0;
                    assert!(ms > before - 2.0 && ms < after + 2.0, "clock {ms} ms vs system {before}..{after} ms");
                    // a fresh frame, then many reads hopping between cores
                    super::anchor();
                    let mut last = (std::time::Instant::now(), super::ticks());
                    for _ in 0..200_000 {
                        let at = std::time::Instant::now();
                        let t = super::ticks();
                        let real = last.0.elapsed().as_secs_f64() * 1000.0;
                        let jump = super::ticks_to_ms(t.wrapping_sub(last.1));
                        assert!(jump < real + 1.0, "jump of {jump} ms in {real} ms");
                        last = (at, t);
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
    }
}
