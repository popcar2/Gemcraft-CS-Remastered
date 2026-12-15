//! A persistent pool of render threads. Starting threads for every frame
//! costs tens of microseconds per thread; these threads wait on a condition
//! variable between frames instead.

use std::sync::{Condvar, Mutex, OnceLock};

/// A job borrowed for the duration of one `run` call.
#[derive(Clone, Copy)]
struct Job(*const (dyn Fn() + Sync));
unsafe impl Send for Job {}

struct State {
    /// bumped for every job, so a worker runs each job once
    generation: u64,
    job: Option<Job>,
    /// workers still running the current job
    running: usize,
}

pub struct Pool {
    workers: usize,
    state: Mutex<State>,
    wake: Condvar,
    done: Condvar,
    /// one job at a time
    busy: Mutex<()>,
}

impl Pool {
    fn start(workers: usize) -> &'static Pool {
        let p: &'static Pool = Box::leak(Box::new(Pool {
            workers,
            state: Mutex::new(State { generation: 0, job: None, running: 0 }),
            wake: Condvar::new(),
            done: Condvar::new(),
            busy: Mutex::new(()),
        }));
        for i in 0..workers {
            std::thread::Builder::new()
                .name(format!("render-{i}"))
                .spawn(move || p.worker())
                .expect("could not start a render thread");
        }
        p
    }

    fn worker(&self) {
        let mut seen = 0u64;
        loop {
            let job = {
                let mut s = self.state.lock().unwrap();
                while s.generation == seen {
                    s = self.wake.wait(s).unwrap();
                }
                seen = s.generation;
                s.job
            };
            if let Some(Job(f)) = job {
                // `run` keeps the closure alive until every worker reports back
                unsafe { (*f)() };
            }
            let mut s = self.state.lock().unwrap();
            s.running -= 1;
            if s.running == 0 {
                self.done.notify_one();
            }
        }
    }

    /// Run `f` on every pool thread and on the caller, and return when all
    /// of them have finished. `f` usually pulls work items from a shared
    /// counter until none are left.
    pub fn run(&self, f: &(dyn Fn() + Sync)) {
        if self.workers == 0 || super::work::in_task() {
            f();
            return;
        }
        // (pool threads may look at pixels that tasks still write)
        super::work::flush();
        let Ok(_one) = self.busy.try_lock() else {
            // a job started from inside a job: run it here
            f();
            return;
        };
        // erase the lifetime: the wait below outlives every use
        let job: *const (dyn Fn() + Sync + 'static) = unsafe { std::mem::transmute(f as *const (dyn Fn() + Sync)) };
        {
            let mut s = self.state.lock().unwrap();
            s.job = Some(Job(job));
            s.running = self.workers;
            s.generation += 1;
            self.wake.notify_all();
        }
        f();
        let mut s = self.state.lock().unwrap();
        while s.running > 0 {
            s = self.done.wait(s).unwrap();
        }
        s.job = None;
    }
}

/// The render pool: GCCS_RENDER_THREADS threads, else one per CPU (max 16).
pub fn pool() -> &'static Pool {
    static P: OnceLock<&'static Pool> = OnceLock::new();
    P.get_or_init(|| Pool::start(super::render_threads() - 1))
}

/// Run `f` over the ranges of 0..n, `piece` at a time, on the render pool.
/// Each index is handled exactly once, so the result does not depend on the
/// number of threads when `f` writes only to its own indices.
pub fn par_for(n: usize, piece: usize, f: &(dyn Fn(std::ops::Range<usize>) + Sync)) {
    let piece = piece.max(1);
    if n <= piece || super::work::in_task() {
        f(0..n);
        return;
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    pool().run(&|| loop {
        let a = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) * piece;
        if a >= n {
            break;
        }
        f(a..(a + piece).min(n));
    });
}

/// A pointer that may be shared between pool threads that write to
/// disjoint parts of what it points to.
#[derive(Clone, Copy)]
pub struct SharedMut<T>(pub *mut T);
unsafe impl<T> Send for SharedMut<T> {}
unsafe impl<T> Sync for SharedMut<T> {}

impl<T> SharedMut<T> {
    /// (a method, so closures capture the whole Sync wrapper)
    pub fn ptr(&self) -> *mut T {
        self.0
    }

    /// # Safety
    /// No two threads may use overlapping ranges at once.
    pub unsafe fn slice(&self, at: usize, len: usize) -> &mut [T] {
        std::slice::from_raw_parts_mut(self.0.add(at), len)
    }
}

/// Run `f` on pieces of `v`, `piece` items at a time (the last may be
/// shorter), on the render pool: it gets where its piece starts and the
/// piece.
pub fn par_chunks<T: Send>(v: &mut [T], piece: usize, f: &(dyn Fn(usize, &mut [T]) + Sync)) {
    let (n, piece) = (v.len(), piece.max(1));
    let out = SharedMut(v.as_mut_ptr());
    par_for(n.div_ceil(piece), 1, &|range| {
        for i in range {
            let a = i * piece;
            // SAFETY: par_for gives each piece to one thread, and the pieces
            // lie in `v`, borrowed until it returns, and do not overlap
            f(a, unsafe { out.slice(a, piece.min(n - a)) });
        }
    });
}

/// Run `f` on each row of `px` (rows of `w` pixels), `piece` rows at a time.
pub fn par_rows(px: &mut [u32], w: usize, piece: usize, f: &(dyn Fn(usize, &mut [u32]) + Sync)) {
    let w = w.max(1);
    par_chunks(px, w * piece.max(1), &|at, part| {
        part.chunks_mut(w).enumerate().for_each(|(i, row)| f(at / w + i, row));
    });
}

/// A pool of an exact size, for tests and the band-equality check.
pub fn with_threads(n: usize) -> &'static Pool {
    static SMALL: OnceLock<Mutex<Vec<(usize, &'static Pool)>>> = OnceLock::new();
    if n == super::render_threads() {
        return pool();
    }
    let mut v = SMALL.get_or_init(Default::default).lock().unwrap();
    if let Some(&(_, p)) = v.iter().find(|(k, _)| *k == n) {
        return p;
    }
    let p = Pool::start(n.max(1) - 1);
    v.push((n, p));
    p
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn every_item_runs_once() {
        let p = Pool::start(3);
        for _ in 0..200 {
            let next = AtomicUsize::new(0);
            let sum = AtomicUsize::new(0);
            p.run(&|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= 100 {
                    break;
                }
                sum.fetch_add(i, Ordering::Relaxed);
            });
            assert_eq!(sum.load(Ordering::Relaxed), 4950);
        }
    }
}
