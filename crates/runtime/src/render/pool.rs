//! A persistent pool of render threads. Starting threads for every frame
//! costs tens of microseconds per thread; these threads wait on a condition
//! variable between frames instead.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

/// A job borrowed for the duration of one `run` call.
#[derive(Clone, Copy)]
struct Job(*const (dyn Fn() + Sync));
unsafe impl Send for Job {}

/// A job of `items` (see `Pool::items`): the caller does not wait for the
/// threads that come late, only for the items. A thread takes part only
/// after it has counted itself in `active` and found the job still open,
/// and the caller closes it and waits for `active` to drop to 0 before the
/// borrowed closure goes away.
struct Items {
    f: *const (dyn Fn(usize) + Sync),
    n: usize,
    next: AtomicUsize,
    done: AtomicUsize,
    active: AtomicUsize,
    closed: AtomicBool,
}
unsafe impl Send for Items {}
unsafe impl Sync for Items {}

impl Items {
    /// Take items until none are left.
    fn work(&self) {
        loop {
            let i = self.next.fetch_add(1, Ordering::Relaxed);
            if i >= self.n {
                break;
            }
            unsafe { (*self.f)(i) };
            self.done.fetch_add(1, Ordering::Release);
        }
    }
}

#[derive(Clone)]
enum Posted {
    Run(Job),
    Items(Arc<Items>),
}

struct State {
    /// bumped for every job, so a worker runs each job once
    generation: u64,
    job: Option<Posted>,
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
                s.job.clone()
            };
            match job {
                Some(Posted::Run(Job(f))) => {
                    // `run` keeps the closure alive until every worker reports back
                    unsafe { (*f)() };
                }
                Some(Posted::Items(it)) => {
                    it.active.fetch_add(1, Ordering::SeqCst);
                    if !it.closed.load(Ordering::SeqCst) {
                        it.work();
                    }
                    it.active.fetch_sub(1, Ordering::SeqCst);
                    // (`items` does not count the workers back)
                    continue;
                }
                None => {}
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
        self.run_with(f, true)
    }

    /// As run, for a job that looks at no pixels: the open pixel tasks
    /// stay open (starting them now would only put their work in the
    /// job's way).
    pub fn run_no_pixels(&self, f: &(dyn Fn() + Sync)) {
        self.run_with(f, false)
    }

    fn run_with(&self, f: &(dyn Fn() + Sync), pixels: bool) {
        if self.workers == 0 || super::work::in_task() {
            f();
            return;
        }
        // (pool threads may look at pixels that tasks still write)
        if pixels {
            super::work::flush();
        }
        let Ok(_one) = self.busy.try_lock() else {
            // a job started from inside a job: run it here
            f();
            return;
        };
        // erase the lifetime: the wait below outlives every use
        let job: *const (dyn Fn() + Sync + 'static) = unsafe { std::mem::transmute(f as *const (dyn Fn() + Sync)) };
        {
            let mut s = self.state.lock().unwrap();
            s.job = Some(Posted::Run(Job(job)));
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

impl Pool {
    /// Run `f(i)` for every i in 0..n on the pool threads and the caller;
    /// return when every item is done. Unlike `run`, threads that wake up
    /// late are not waited for (they find nothing left to do), which
    /// matters when the machine is busy and the jobs are short.
    pub fn items(&self, n: usize, f: &(dyn Fn(usize) + Sync)) {
        if n == 0 {
            return;
        }
        let Ok(_one) = (if self.workers == 0 || super::work::in_task() { Err(()) } else { self.busy.try_lock().map_err(|_| ()) }) else {
            for i in 0..n {
                f(i);
            }
            return;
        };
        // erase the lifetime: nothing uses `f` after the wait below
        let fp: *const (dyn Fn(usize) + Sync + 'static) = unsafe { std::mem::transmute(f as *const (dyn Fn(usize) + Sync)) };
        let it = Arc::new(Items {
            f: fp,
            n,
            next: AtomicUsize::new(0),
            done: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
        });
        {
            let mut s = self.state.lock().unwrap();
            s.job = Some(Posted::Items(it.clone()));
            s.generation += 1;
            self.wake.notify_all();
        }
        it.work();
        let mut spins = 0u32;
        while it.done.load(Ordering::Acquire) < n {
            spins += 1;
            if spins < 64 {
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
        }
        it.closed.store(true, Ordering::SeqCst);
        while it.active.load(Ordering::SeqCst) != 0 {
            std::thread::yield_now();
        }
        // (the job stays posted for late threads: they see it closed)
    }
}

impl Pool {
    /// Run `helper` on the pool threads (those that wake up in time) while
    /// the caller runs `main`; `helper` must return once `stop` is set,
    /// which happens when `main` returns. Returns `main`'s result. Without
    /// threads to spare (no workers, or a job already running) only `main`
    /// runs: it must be able to do all the work itself.
    pub fn alongside<R>(&self, helper: &(dyn Fn() + Sync), stop: &AtomicBool, main: impl FnOnce() -> R) -> R {
        let Ok(_one) = (if self.workers == 0 || super::work::in_task() { Err(()) } else { self.busy.try_lock().map_err(|_| ()) }) else {
            return main();
        };
        let each = |_: usize| helper();
        let f: &(dyn Fn(usize) + Sync) = &each;
        // erase the lifetime: nothing uses `f` after the wait below
        let fp: *const (dyn Fn(usize) + Sync + 'static) = unsafe { std::mem::transmute(f) };
        let it = Arc::new(Items {
            f: fp,
            n: self.workers,
            next: AtomicUsize::new(0),
            done: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
        });
        {
            let mut s = self.state.lock().unwrap();
            s.job = Some(Posted::Items(it.clone()));
            s.generation += 1;
            self.wake.notify_all();
        }
        let r = main();
        stop.store(true, Ordering::SeqCst);
        it.closed.store(true, Ordering::SeqCst);
        while it.active.load(Ordering::SeqCst) != 0 {
            std::hint::spin_loop();
        }
        r
    }
}

/// Run `f(i)` for i in 0..n on the render pool (see `Pool::items`).
pub fn items(n: usize, f: &(dyn Fn(usize) + Sync)) {
    if n <= 1 {
        if n == 1 {
            f(0);
        }
        return;
    }
    pool().items(n, f);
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
    par_for_with(n, piece, f, true)
}

/// As par_for, for work that looks at no pixels (see Pool::run_no_pixels).
pub fn par_for_no_pixels(n: usize, piece: usize, f: &(dyn Fn(std::ops::Range<usize>) + Sync)) {
    par_for_with(n, piece, f, false)
}

fn par_for_with(n: usize, piece: usize, f: &(dyn Fn(std::ops::Range<usize>) + Sync), pixels: bool) {
    let piece = piece.max(1);
    if n <= piece || super::work::in_task() {
        f(0..n);
        return;
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let job = || loop {
        let a = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed) * piece;
        if a >= n {
            break;
        }
        f(a..(a + piece).min(n));
    };
    if pixels {
        pool().run(&job)
    } else {
        pool().run_no_pixels(&job)
    }
}

/// A pointer that may be shared between pool threads that write to
/// disjoint parts of what it points to.
#[derive(Clone, Copy)]
pub struct SharedMut<T>(pub *mut T);
unsafe impl<T> Send for SharedMut<T> {}
unsafe impl<T> Sync for SharedMut<T> {}

impl<T> SharedMut<T> {
    /// The pointer (a method, so that closures take the whole SharedMut).
    #[inline(always)]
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
