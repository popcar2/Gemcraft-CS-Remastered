//! Pixel work done behind the game's back.
//!
//! The game builds its pictures with thousands of draws, filters and copies
//! and almost never reads the result, least of all the high-resolution
//! copies, which are for display only. Such work becomes tasks here: each
//! names the pixels it writes and reads, waits for the earlier tasks on
//! them, and runs on a thread of its own pool. Any direct look at the
//! pixels (`Plane` through Deref) waits for the tasks writing them, so the
//! game sees every operation as done, in order.
//!
//! Drawings on the same pixels one after another are gathered into a batch
//! first, and a batch on many pixels is split into bands of rows, each
//! applying all operations in order.
//!
//! When every pixel of a plane is overwritten (`renew`) or the plane goes
//! away, the work on it that nothing has read is dropped.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

type Job = Box<dyn FnOnce() + Send>;

pub struct Task {
    /// tasks (and the batch being open) this one waits for
    left: AtomicUsize,
    job: Mutex<Option<Job>>,
    /// tasks waiting for this one; None once it is done
    next: Mutex<Option<Vec<Arc<Task>>>>,
    done: AtomicBool,
    /// the game is likely to read the result
    urgent: bool,
    /// set when nothing will look at the pixels it writes (Plane::dropped)
    dropped: Option<Arc<AtomicBool>>,
}

#[derive(Default)]
struct Queue {
    urgent: VecDeque<Arc<Task>>,
    later: VecDeque<Arc<Task>>,
    idle: usize,
    /// threads running tasks from `later`
    slow: usize,
    /// an idle thread was woken and has not looked at the queue yet: it
    /// will wake the next one if there is more to do (waking one per task
    /// costs the game thread more than making the task)
    waking: bool,
}

impl Queue {
    /// The next task for a pool thread. Some threads are kept for urgent
    /// tasks, which the game may be waiting for.
    fn next(&mut self) -> Option<Arc<Task>> {
        if let Some(t) = self.urgent.pop_front() {
            return Some(t);
        }
        let n = workers();
        if self.slow + (n / 4).min(4) < n {
            if let Some(t) = self.later.pop_front() {
                self.slow += 1;
                return Some(t);
            }
        }
        None
    }
}

impl Queue {
    /// Wake another thread? (The caller does, if so.)
    fn should_wake(&mut self) -> bool {
        let n = workers();
        let work = !self.urgent.is_empty() || !self.later.is_empty() && self.slow + (n / 4).min(4) < n;
        let wake = work && self.idle > 0 && !self.waking;
        self.waking |= wake;
        wake
    }
}

fn workers() -> usize {
    super::render_threads().saturating_sub(2).max(1)
}

struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
    /// threads in `wait`, woken as tasks finish
    waiting: AtomicUsize,
    finished: Condvar,
    /// tasks made and not yet done
    open: AtomicUsize,
    /// bytes of replaced buffers still in use by tasks
    held: AtomicUsize,
}

static S: Shared = Shared {
    queue: Mutex::new(Queue { urgent: VecDeque::new(), later: VecDeque::new(), idle: 0, slow: 0, waking: false }),
    wake: Condvar::new(),
    waiting: AtomicUsize::new(0),
    finished: Condvar::new(),
    open: AtomicUsize::new(0),
    held: AtomicUsize::new(0),
};

thread_local! {
    static IN_TASK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// the `dropped` of the task this thread is running
    static DROPPED: std::cell::Cell<*const AtomicBool> = const { std::cell::Cell::new(std::ptr::null()) };
    /// batches still taking operations (the game thread's)
    static OPEN: std::cell::RefCell<Vec<Batch>> = const { std::cell::RefCell::new(Vec::new()) };
    static ANY_OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Is this thread running a task? (Its loops stay on the thread.)
#[inline]
pub fn in_task() -> bool {
    IN_TASK.with(|t| t.get())
}

/// Is this thread running a task whose pixels nothing will look at any
/// more? It may leave them half done.
#[inline]
pub fn cancelled() -> bool {
    let d = DROPPED.with(|d| d.get());
    // SAFETY: set by Task::run for as long as it runs, and the task keeps it
    !d.is_null() && unsafe { (*d).load(Relaxed) }
}

/// GCCS_NO_ASYNC: do all pixel work at once, on the game thread.
pub fn enabled() -> bool {
    !crate::log::env_flag!("GCCS_NO_ASYNC") && super::render_threads() > 1
}

fn start_workers() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        for i in 0..workers() {
            std::thread::Builder::new()
                .name(format!("pixels-{i}"))
                .spawn(|| {
                    let mut slow = false;
                    loop {
                        let t = {
                            let mut q = S.queue.lock().unwrap();
                            if slow {
                                q.slow -= 1;
                            }
                            loop {
                                if let Some(t) = q.next() {
                                    if q.should_wake() {
                                        S.wake.notify_one();
                                    }
                                    break t;
                                }
                                q.idle += 1;
                                q = S.wake.wait(q).unwrap();
                                q.idle -= 1;
                                q.waking = false;
                            }
                        };
                        slow = !t.urgent;
                        t.run();
                    }
                })
                .expect("could not start a pixel thread");
        }
    });
}

impl Task {
    fn new(urgent: bool, dropped: Option<Arc<AtomicBool>>) -> Arc<Task> {
        start_workers();
        S.open.fetch_add(1, Relaxed);
        Arc::new(Task { left: AtomicUsize::new(1), job: Mutex::new(None), next: Mutex::new(Some(Vec::new())), done: AtomicBool::new(false), urgent, dropped })
    }

    /// Does nothing depend on what it reads any more?
    fn over(&self) -> bool {
        self.done.load(Acquire) || self.dropped.as_ref().is_some_and(|d| d.load(Relaxed))
    }

    fn after(self: &Arc<Task>, other: &Arc<Task>) {
        if other.done.load(Acquire) || Arc::ptr_eq(self, other) {
            return;
        }
        if let Some(n) = other.next.lock().unwrap().as_mut() {
            self.left.fetch_add(1, Relaxed);
            n.push(self.clone());
        }
    }

    /// One thing less to wait for.
    fn ready(self: Arc<Task>) {
        if self.left.fetch_sub(1, AcqRel) != 1 {
            return;
        }
        let mut q = S.queue.lock().unwrap();
        if self.urgent {
            q.urgent.push_back(self);
        } else {
            q.later.push_back(self);
        }
        let idle = q.should_wake();
        drop(q);
        if idle {
            S.wake.notify_one();
        }
        // a thread in `wait` may take it
        if S.waiting.load(SeqCst) > 0 {
            S.finished.notify_all();
        }
    }

    fn submit(self: Arc<Task>, job: Job) {
        *self.job.lock().unwrap() = Some(job);
        self.ready();
    }

    fn run(&self) {
        let was = IN_TASK.with(|t| t.replace(true));
        let dropped = self.dropped.as_ref().map_or(std::ptr::null(), |d| Arc::as_ptr(d));
        let was_dropped = DROPPED.with(|d| d.replace(dropped));
        if let Some(j) = self.job.lock().unwrap().take() {
            j();
        }
        DROPPED.with(|d| d.set(was_dropped));
        IN_TASK.with(|t| t.set(was));
        let next = self.next.lock().unwrap().take();
        self.done.store(true, SeqCst);
        S.open.fetch_sub(1, Relaxed);
        for n in next.into_iter().flatten() {
            n.ready();
        }
        if S.waiting.load(SeqCst) > 0 {
            // (the lock orders this with a waiter about to sleep)
            drop(S.queue.lock().unwrap());
            S.finished.notify_all();
        }
    }
}

/// Wait for a task, doing other ready tasks meanwhile.
fn wait(t: &Arc<Task>) {
    while !t.done.load(Acquire) {
        step(t.urgent, || t.done.load(SeqCst));
    }
}

/// Run a ready task (only an `urgent` one: others may take long), or sleep
/// until one finishes or `enough`.
fn step(urgent: bool, enough: impl Fn() -> bool) {
    let mut q = S.queue.lock().unwrap();
    if let Some(t) = q.urgent.pop_front().or_else(|| if urgent { None } else { q.later.pop_front() }) {
        drop(q);
        t.run();
        return;
    }
    S.waiting.fetch_add(1, SeqCst);
    if !enough() {
        drop(S.finished.wait_timeout(q, std::time::Duration::from_millis(5)).unwrap());
    } else {
        drop(q);
    }
    S.waiting.fetch_sub(1, SeqCst);
}

// ------------------------------------------------------------------ planes

/// The pixels of a bitmap or of its high-resolution copy, and the tasks at
/// work on them.
#[derive(Default)]
pub struct Plane {
    v: Vec<u32>,
    /// tasks that write it (all of them must finish before it is read)
    write: Vec<Arc<Task>>,
    /// tasks that read it as those leave it
    reads: Vec<Arc<Task>>,
    /// tasks that read it at any time since it was last renewed
    all_reads: Vec<Arc<Task>>,
    /// set when the tasks writing it need not go on
    dropped: Option<Arc<AtomicBool>>,
}

/// The rows of a plane (w x h) an operation works on: nothing else has
/// them meanwhile.
pub struct Band<'a> {
    /// rows y0..y1
    pub px: &'a mut [u32],
    pub w: i32,
    pub h: i32,
    pub y0: i32,
    pub y1: i32,
}

impl Band<'_> {
    /// Columns x0..x1 of row y (which must be one of the band's).
    #[inline]
    pub fn row(&mut self, y: i32, x0: i32, x1: i32) -> &mut [u32] {
        let at = (y - self.y0) as usize * self.w as usize;
        &mut self.px[at..at + self.w as usize][x0 as usize..x1 as usize]
    }

    /// The part of rows a..b that the band has, and its first row.
    pub fn rows(&mut self, a: i32, b: i32) -> (&mut [u32], i32) {
        let (a, b) = (a.max(self.y0), b.min(self.y1));
        if a >= b {
            return (&mut [], a);
        }
        let w = self.w as usize;
        (&mut self.px[(a - self.y0) as usize * w..(b - self.y0) as usize * w], a)
    }
}

/// A plane (w x h) an operation reads.
#[derive(Clone, Copy)]
pub struct Source<'a> {
    pub px: &'a [u32],
    pub w: i32,
    pub h: i32,
}

impl<'a> Source<'a> {
    #[inline]
    pub fn row(&self, y: i32) -> &'a [u32] {
        &self.px[y as usize * self.w as usize..][..self.w as usize]
    }
}

/// A plane to read and its size.
pub type Input<'a> = (&'a mut Plane, (u32, u32));

// The only places where tasks get at pixels through pointers. What makes
// that sound, all of it kept by this module:
// - A buffer stays where it is, at its length, while tasks use it: only
//   DerefMut gives out the Vec, after waiting for all tasks on the plane,
//   and Drop and `renew` leave the buffer to a task that runs after them.
// - A task writing a plane runs after all earlier tasks writing or reading
//   it, and a task reading it after all earlier ones writing it
//   (make_tasks, and `rows` for operations that join a batch). So while a
//   task writes rows, no task reads the plane, and the bands of one batch
//   do not overlap.
// - Deref waits for the tasks writing a plane before it gives out the
//   pixels; new ones are queued only through `&mut Plane`.

/// A plane being written.
#[derive(Clone, Copy)]
struct RawDst {
    px: *mut u32,
    w: i32,
    h: i32,
}
unsafe impl Send for RawDst {}

impl RawDst {
    fn of(p: &mut Plane, (w, h): (u32, u32)) -> RawDst {
        assert!(p.v.len() >= w as usize * h as usize && w <= i32::MAX as u32 && h <= i32::MAX as u32);
        RawDst { px: p.v.as_mut_ptr(), w: w as i32, h: h as i32 }
    }

    /// # Safety
    /// In a task writing the plane, for rows no other task has.
    unsafe fn band<'a>(self, y0: i32, y1: i32) -> Band<'a> {
        debug_assert!(0 <= y0 && y0 <= y1 && y1 <= self.h);
        let w = self.w as usize;
        let px = std::slice::from_raw_parts_mut(self.px.add(y0 as usize * w), (y1 - y0) as usize * w);
        Band { px, w: self.w, h: self.h, y0, y1 }
    }
}

/// A plane being read.
#[derive(Clone, Copy)]
struct RawSrc {
    px: *const u32,
    w: i32,
    h: i32,
}
unsafe impl Send for RawSrc {}
unsafe impl Sync for RawSrc {}

type RawSrcs = smallvec::SmallVec<[RawSrc; 2]>;

fn sources(reads: &[Input]) -> RawSrcs {
    let one = |(p, (w, h)): &Input| {
        assert!(p.v.len() >= *w as usize * *h as usize && *w <= i32::MAX as u32 && *h <= i32::MAX as u32);
        RawSrc { px: p.v.as_ptr(), w: *w as i32, h: *h as i32 }
    };
    reads.iter().map(one).collect()
}

/// # Safety
/// In a task that reads these planes.
unsafe fn with_sources(s: &[RawSrc], f: impl FnOnce(&[Source])) {
    let v: smallvec::SmallVec<[Source; 2]> = s.iter().map(|s| Source { px: std::slice::from_raw_parts(s.px, s.w as usize * s.h as usize), w: s.w, h: s.h }).collect();
    f(&v)
}

impl From<Vec<u32>> for Plane {
    fn from(v: Vec<u32>) -> Plane {
        Plane { v, write: Vec::new(), reads: Vec::new(), all_reads: Vec::new(), dropped: None }
    }
}

impl Plane {
    /// Is work on it unfinished? (Forgets tasks that are done.)
    pub fn busy(&mut self) -> bool {
        if !self.write.is_empty() && self.write.iter().all(|t| t.done.load(Acquire)) {
            self.write.clear();
        }
        self.write.len() + self.reads.len() > 0 && {
            self.reads.retain(|t| !t.done.load(Acquire));
            self.write.len() + self.reads.len() > 0
        }
    }

    /// Nothing will look at these pixels any more: drop the unfinished
    /// work on them, unless another task reads them whose own result is
    /// still wanted (false then).
    fn abandon(&mut self) -> bool {
        let over = self.all_reads.iter().all(|t| t.over());
        if over {
            if let Some(d) = &self.dropped {
                d.store(true, Relaxed);
            }
        }
        over
    }

    fn read_by(&mut self, tasks: &[Arc<Task>]) {
        for l in [&mut self.reads, &mut self.all_reads] {
            if l.len() >= 16 {
                l.retain(|t| !t.done.load(Acquire));
            }
            l.extend_from_slice(tasks);
        }
    }

    /// Is it being written? (A drawing not started yet counts.)
    pub fn busy_writing(&self) -> bool {
        self.written()
    }

    /// Is it being written?
    fn written(&self) -> bool {
        self.write.iter().any(|t| !t.done.load(Acquire))
    }

    /// Pixels held (without waiting).
    pub fn size(&self) -> usize {
        self.v.len()
    }

    /// Every pixel is about to be overwritten: go on with another buffer
    /// instead of waiting for the tasks on this one. Its pixels hold
    /// anything.
    pub fn renew(&mut self) {
        if self.busy() {
            if self.abandon() {
                // no task here has anything left to do: the ones to come
                // wait for them as always, but not for long (a buffer for
                // each of ten redraws in a frame costs more). An open batch
                // must not take new operations: it is dropped.
                flush_one(self);
                self.dropped = None;
                return;
            }
            let n = self.v.len();
            let old = std::mem::replace(self, Plane::from(take_buffer(n)));
            drop(old);
        }
    }
}

impl std::ops::Deref for Plane {
    type Target = Vec<u32>;
    #[inline]
    fn deref(&self) -> &Vec<u32> {
        if !self.write.is_empty() {
            flush();
            self.write.iter().for_each(wait);
        }
        &self.v
    }
}

impl std::ops::DerefMut for Plane {
    #[inline]
    fn deref_mut(&mut self) -> &mut Vec<u32> {
        if self.write.len() + self.reads.len() > 0 {
            flush();
            self.write.drain(..).chain(self.reads.drain(..)).for_each(|t| wait(&t));
            self.all_reads.retain(|t| !t.done.load(Acquire));
        }
        &mut self.v
    }
}

impl Drop for Plane {
    fn drop(&mut self) {
        if !self.busy() {
            return;
        }
        self.abandon();
        // the tasks still use the buffer: it goes when they are done
        let v = std::mem::take(&mut self.v);
        let t = Task::new(false, None);
        self.write.iter().chain(&self.reads).for_each(|o| t.after(o));
        S.held.fetch_add(v.len() * 4, Relaxed);
        t.submit(Box::new(move || {
            S.held.fetch_sub(v.len() * 4, Relaxed);
            give_buffer(v);
        }));
    }
}

/// Buffers of planes given up, for the next ones of the same size.
static SPARE: Mutex<Vec<Vec<u32>>> = Mutex::new(Vec::new());
const SPARES: usize = 48;
/// Largest buffer kept, in pixels: a copy of the battlefield is 2.8 million
/// on a 2560x1440 screen and 6.2 million on a 4K one. Getting such a buffer
/// from the system each time has all threads wait for each other as its
/// pages are mapped.
const KEEP_MAX: usize = 1 << 23;
/// Most pixels kept in SPARE, and in SCRATCH (128 MiB each).
const KEEP_ALL: usize = 1 << 25;

/// Put `v` with the buffers kept, dropping the oldest ones past `most`.
fn keep(all: &Mutex<Vec<Vec<u32>>>, v: Vec<u32>, most: usize) {
    if v.capacity() > KEEP_MAX {
        return;
    }
    // (freed after the lock: that takes a while)
    let mut old: smallvec::SmallVec<[Vec<u32>; 4]> = Default::default();
    let mut s = all.lock().unwrap();
    s.push(v);
    let mut sum: usize = s.iter().map(|v| v.capacity()).sum();
    while s.len() > most || sum > KEEP_ALL {
        let v = s.remove(0);
        sum -= v.capacity();
        old.push(v);
    }
    drop(s);
}

/// Bytes kept in SPARE and SCRATCH (GCCS_MEM_STATS).
pub fn spare_bytes() -> (usize, usize) {
    let a = SPARE.lock().unwrap().iter().map(|v| v.capacity() * 4).sum();
    let b = SCRATCH.lock().unwrap().iter().map(|v| v.capacity() * 4).sum();
    (a, b)
}

fn take_buffer(n: usize) -> Vec<u32> {
    let mut s = SPARE.lock().unwrap();
    match s.iter().rposition(|v| v.len() == n) {
        Some(i) => s.swap_remove(i),
        None => {
            drop(s);
            vec![0; n]
        }
    }
}

fn give_buffer(v: Vec<u32>) {
    keep(&SPARE, v, SPARES);
}

/// Let go of the spare buffers once nothing is at work (called every frame).
pub fn next_frame() {
    thread_local!(static QUIET: std::cell::Cell<u32> = const { std::cell::Cell::new(0) });
    flush();
    if S.open.load(Relaxed) > 0 {
        QUIET.with(|q| q.set(0));
        return;
    }
    QUIET.with(|q| {
        q.set(q.get().saturating_add(1));
        if q.get() == 60 {
            // (on a thread of its own: it takes some milliseconds)
            let _ = std::thread::Builder::new().name("give-back".into()).spawn(|| {
                SPARE.lock().unwrap().clear();
                let kept = std::mem::take(&mut *SCRATCH.lock().unwrap());
                drop(kept);
                give_back();
            });
        }
    });
}

/// Return freed memory to the system (glibc keeps it for later).
pub fn give_back() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: may be called at any time, from any thread
        unsafe { malloc_trim(0) };
    }
}

/// Called first in main: have threads share two heaps. glibc would give
/// each pixel thread its own, and each would keep the buffers freed there:
/// 0.2 GB more after loading. Blocks of 4 MiB and more (pixel planes) are
/// mapped on their own, so that freeing one gives it back at once: glibc
/// otherwise raises that limit as large blocks are freed and puts them in
/// the heap, where freed ones in between stay (about 0.1 GB at the start
/// of a battle). GCCS_MMAP_KB=n sets the limit (0: glibc's own).
pub fn share_heaps() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn mallopt(param: i32, value: i32) -> i32;
        }
        const M_ARENA_MAX: i32 = -8;
        const M_MMAP_THRESHOLD: i32 = -3;
        // SAFETY: no other thread runs yet
        unsafe { mallopt(M_ARENA_MAX, 2) };
        let kb: i32 = std::env::var("GCCS_MMAP_KB").ok().and_then(|v| v.parse().ok()).unwrap_or(4096);
        if kb > 0 {
            // SAFETY: as above
            unsafe { mallopt(M_MMAP_THRESHOLD, kb * 1024) };
        }
    }
}

// ------------------------------------------------------------------ submitting

/// An operation on rows of a plane, reading others (in the order they were
/// given): it must give the same pixels however the rows are split.
pub type RowOp = Box<dyn Fn(&mut Band, &[Source]) + Send + Sync>;

struct Batch {
    /// the plane's buffer (compared only)
    key: *const u32,
    plane: RawDst,
    ops: Vec<(RowOp, RawSrcs)>,
    /// one per band
    tasks: Vec<Arc<Task>>,
    cost: usize,
    dropped: Arc<AtomicBool>,
}

/// Pixels worked on before a batch starts, and operations in it.
const BATCH_COST: usize = 1 << 21;
const BATCH_OPS: usize = 1024;
/// Pixels of a plane per band: urgent work is split finer, to be done sooner.
const BAND_PX: usize = 1 << 18;
const BAND_PX_URGENT: usize = 1 << 15;

impl Batch {
    fn start(self) {
        let ops = Arc::new(self.ops);
        let n = self.tasks.len() as i32;
        let p = self.plane;
        for (i, t) in self.tasks.into_iter().enumerate() {
            let i = i as i32;
            let (b0, b1) = (p.h * i / n, p.h * (i + 1) / n);
            let (ops, dropped) = (ops.clone(), self.dropped.clone());
            t.submit(Box::new(move || {
                // (the whole wrapper, not its pointer alone)
                let p = { p };
                for (op, reads) in ops.iter() {
                    if dropped.load(Relaxed) {
                        return;
                    }
                    // SAFETY: the batch's tasks have disjoint rows, and come
                    // after what wrote the planes read
                    unsafe { with_sources(reads, |s| op(&mut p.band(b0, b1), s)) };
                }
            }));
        }
    }
}

/// Start the open batches.
#[inline]
pub fn flush() {
    if ANY_OPEN.with(|a| a.get()) {
        ANY_OPEN.with(|a| a.set(false));
        let all = OPEN.with(|o| std::mem::take(&mut *o.borrow_mut()));
        all.into_iter().for_each(Batch::start);
    }
}

/// Start the open batch on a plane, if there is one.
fn flush_one(p: &Plane) {
    let key = p.v.as_ptr();
    let b = OPEN.with(|o| {
        let mut o = o.borrow_mut();
        o.iter().position(|b| b.key == key).map(|i| o.remove(i))
    });
    if let Some(b) = b {
        b.start();
    }
}

/// Hold the game back when tasks or the memory they hold pile up.
fn throttle() {
    let full = || S.open.load(Relaxed) > 20_000 || S.held.load(Relaxed) > 384 << 20;
    if full() {
        flush();
        while full() {
            step(false, || !full());
        }
    }
}

fn make_tasks(n: usize, dst: &mut Plane, reads: &mut [Input], urgent: bool) -> Vec<Arc<Task>> {
    let dropped = dst.dropped.get_or_insert_with(Default::default).clone();
    let tasks: Vec<_> = (0..n).map(|_| Task::new(urgent, Some(dropped.clone()))).collect();
    for t in &tasks {
        for o in dst.write.iter().chain(&dst.reads).chain(reads.iter().flat_map(|r| &r.0.write)) {
            t.after(o);
        }
    }
    for (r, _) in reads {
        r.read_by(&tasks);
    }
    dst.reads.clear();
    dst.write.clone_from(&tasks);
    tasks
}

/// Queue a row operation on `dst` (w x h), reading `reads` (other planes).
/// `cost`: pixels it works on, about. `urgent`: the game may read the result.
pub fn rows(dst: &mut Plane, (w, h): (u32, u32), reads: &mut [Input], cost: usize, urgent: bool, op: RowOp) {
    throttle();
    let (key, plane, from) = (dst.v.as_ptr(), RawDst::of(dst, (w, h)), sources(reads));
    // what is read is what the operations so far leave
    reads.iter().for_each(|r| flush_one(r.0));
    let op = if reads.iter().any(|r| r.0.written()) {
        // (joining an open batch could make two batches wait for each other)
        flush_one(dst);
        op
    } else {
        let left = OPEN.with(|o| {
            let mut o = o.borrow_mut();
            let Some(b) = o.iter_mut().find(|b| b.key == key) else { return Some(op) };
            assert!((b.plane.w, b.plane.h) == (plane.w, plane.h));
            for (r, _) in reads.iter_mut() {
                if !r.reads.last().is_some_and(|l| b.tasks.last().is_some_and(|t| Arc::ptr_eq(t, l))) {
                    r.read_by(&b.tasks);
                }
            }
            b.ops.push((op, from.clone()));
            b.cost += cost;
            None
        });
        match left {
            Some(op) => op,
            None => {
                let full = OPEN.with(|o| o.borrow().iter().any(|b| b.key == key && (b.cost > BATCH_COST || b.ops.len() >= BATCH_OPS)));
                if full {
                    flush_one(dst);
                }
                return;
            }
        }
    };
    let px = w as usize * h as usize;
    let bands = (px / if urgent { BAND_PX_URGENT } else { BAND_PX }).clamp(1, 16).min(h.max(1) as usize);
    let tasks = make_tasks(bands, dst, reads, urgent);
    let dropped = dst.dropped.get_or_insert_with(Default::default).clone();
    let b = Batch { key, plane, ops: vec![(op, from)], tasks, cost, dropped };
    if cost > BATCH_COST {
        b.start();
        return;
    }
    OPEN.with(|o| o.borrow_mut().push(b));
    ANY_OPEN.with(|a| a.set(true));
}

/// Queue a task writing `dst` (w x h), all of it one band, and reading `reads`.
pub fn whole(dst: &mut Plane, size: (u32, u32), reads: &mut [Input], urgent: bool, op: impl FnOnce(&mut Band, &[Source]) + Send + 'static) {
    throttle();
    flush_one(dst);
    reads.iter().for_each(|r| flush_one(r.0));
    let (plane, from) = (RawDst::of(dst, size), sources(reads));
    let t = make_tasks(1, dst, reads, urgent).pop().unwrap();
    let dropped = dst.dropped.get_or_insert_with(Default::default).clone();
    t.submit(Box::new(move || {
        let plane = { plane };
        if !dropped.load(Relaxed) {
            // SAFETY: the only task writing the plane, after what wrote the
            // planes read
            unsafe { with_sources(&from, |s| op(&mut plane.band(0, plane.h), s)) };
        }
    }));
}

/// Run an operation on the whole of `dst` (w x h) here and now.
pub fn now(dst: &mut Plane, (w, h): (u32, u32), reads: &[Input], op: impl FnOnce(&mut Band, &[Source])) {
    let from: smallvec::SmallVec<[Source; 2]> = reads.iter().map(|(p, (w, h))| Source { px: &p[..*w as usize * *h as usize], w: *w as i32, h: *h as i32 }).collect();
    let px = &mut dst[..w as usize * h as usize];
    op(&mut Band { px, w: w as i32, h: h as i32, y0: 0, y1: h as i32 }, &from);
}

// ------------------------------------------------------------------ scratch

/// Buffers for `scratch`, shared by all threads; dropped when no work has
/// come for a while.
static SCRATCH: Mutex<Vec<Vec<u32>>> = Mutex::new(Vec::new());

/// A buffer for the length of one operation, reused by later ones:
/// fresh memory costs a page fault every 1024 pixels.
pub struct Scratch(Vec<u32>);

/// `n` pixels, all 0.
pub fn scratch(n: usize) -> Scratch {
    let mut v = {
        let mut s = SCRATCH.lock().unwrap();
        // the smallest that is large enough, or else the largest
        let fits = |v: &Vec<u32>| if v.capacity() >= n { (0, v.capacity()) } else { (1, usize::MAX - v.capacity()) };
        let i = (0..s.len()).min_by_key(|&i| fits(&s[i]));
        i.map(|i| s.swap_remove(i)).unwrap_or_default()
    };
    v.clear();
    v.resize(n, 0);
    Scratch(v)
}

impl Drop for Scratch {
    fn drop(&mut self) {
        keep(&SCRATCH, std::mem::take(&mut self.0), 4 * workers());
    }
}

impl std::ops::Deref for Scratch {
    type Target = [u32];
    fn deref(&self) -> &[u32] {
        &self.0
    }
}
impl std::ops::DerefMut for Scratch {
    fn deref_mut(&mut self) -> &mut [u32] {
        &mut self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Random operations on a few planes, against doing them at once.
    #[test]
    fn same_as_in_order() {
        let mut seed = 7u32;
        let mut next = move |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 12) % n
        };
        // the last plane is large enough for several bands
        let sizes = [(40u32, 30u32), (40, 30), (40, 30), (1100, 700)];
        let mut planes: Vec<Plane> = sizes.iter().map(|&(w, h)| Plane::from(vec![1u32; (w * h) as usize])).collect();
        let mut plain: Vec<Vec<u32>> = planes.iter().map(|p| p.to_vec()).collect();
        for _ in 0..6000 {
            let (d, s, k) = (next(4) as usize, next(4) as usize, next(1000));
            let (w, h) = sizes[d];
            match next(8) {
                0 => {
                    planes[d].renew();
                    rows(&mut planes[d], (w, h), &mut [], 100, false, Box::new(move |b, _| b.px.fill(k)));
                    plain[d].fill(k);
                }
                1 => assert_eq!(*planes[d], plain[d]),
                2 if d != s => {
                    let n = plain[s].len().min(plain[d].len());
                    let (a, b) = two(&mut planes, d, s);
                    whole(a, (w, h), &mut [(b, sizes[s])], true, move |b, s| {
                        b.px[..n].iter_mut().zip(&s[0].px[..n]).for_each(|(d, s)| *d = d.wrapping_mul(3) ^ s);
                    });
                    let s = plain[s].clone();
                    plain[d].iter_mut().zip(&s).for_each(|(d, s)| *d = d.wrapping_mul(3) ^ s);
                }
                3 if d != s && sizes[d] == sizes[s] => {
                    let (a, b) = two(&mut planes, d, s);
                    rows(a, (w, h), &mut [(b, (w, h))], 1200, false, Box::new(move |b, s| {
                        for y in b.y0..b.y1 {
                            b.row(y, 0, w as i32).iter_mut().zip(s[0].row(y)).for_each(|(d, s)| *d = d.wrapping_add(*s));
                        }
                    }));
                    let s = plain[s].clone();
                    plain[d].iter_mut().zip(&s).for_each(|(d, s)| *d = d.wrapping_add(*s));
                }
                4 => {
                    planes[d][3] = k;
                    plain[d][3] = k;
                }
                _ => {
                    rows(&mut planes[d], (w, h), &mut [], 5000, false, Box::new(move |b, _| b.px.iter_mut().for_each(|v| *v = v.wrapping_mul(5) ^ k)));
                    plain[d].iter_mut().for_each(|v| *v = v.wrapping_mul(5) ^ k);
                }
            }
        }
        for (a, b) in planes.iter().zip(&plain) {
            assert_eq!(**a, *b);
        }
    }

    /// Redraws of a frame one after another, as redrawBuildings makes them:
    /// two layers cleared and drawn, one filtered and drawn into the other.
    /// Only the last counts, and the pixels must be exactly its.
    #[test]
    fn repeated_redraws_leave_the_last() {
        let size = (1100u32, 700u32);
        let n = (size.0 * size.1) as usize;
        let mut planes = [Plane::from(vec![1u32; n]), Plane::from(vec![2u32; n])];
        for round in 0..200u32 {
            let redraws = 1 + round % 7;
            for r in 0..redraws {
                let k = round * 16 + r;
                let [a, b] = &mut planes;
                for p in [&mut *a, &mut *b] {
                    p.renew();
                    rows(p, size, &mut [], n, false, Box::new(|t, _| t.px.fill(0)));
                }
                for i in 0..5 {
                    rows(b, size, &mut [], 100, false, Box::new(move |t, _| (t.y0..t.y1).for_each(|y| t.row(y, 0, 1100).iter_mut().for_each(|p| *p = p.wrapping_mul(31) + k + i + y as u32))));
                }
                whole(b, size, &mut [], true, |t, _| t.px.iter_mut().for_each(|p| *p ^= *p >> 3));
                rows(a, size, &mut [(b, size)], n, false, Box::new(|t, s| (t.y0..t.y1).for_each(|y| t.row(y, 0, 1100).copy_from_slice(s[0].row(y)))));
            }
            if round % 3 == 0 {
                continue;
            }
            let k = round * 16 + redraws - 1;
            let want = |y: u32| {
                let v = (0..5).fold(0u32, |p, i| p.wrapping_mul(31) + k + i + y);
                v ^ (v >> 3)
            };
            for (p, name) in planes.iter().zip(["walls", "walls before"]) {
                assert!(p.chunks(1100).enumerate().all(|(y, row)| row.iter().all(|&v| v == want(y as u32))), "{name}, round {round}");
            }
        }
    }

    fn two(p: &mut [Plane], a: usize, b: usize) -> (&mut Plane, &mut Plane) {
        assert_ne!(a, b);
        let (x, y) = p.split_at_mut(a.max(b));
        let (x, y) = (&mut x[a.min(b)], &mut y[0]);
        if a < b { (x, y) } else { (y, x) }
    }
}
