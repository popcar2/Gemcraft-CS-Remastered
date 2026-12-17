//! Values, heap objects, strings and the garbage collector.
//!
//! The collector is a precise mark-and-sweep that only runs between frames,
//! when no ActionScript code is on the native stack. All roots are therefore
//! known exactly: the VM's tables, the display list, inline caches, timers
//! and event listeners. Generated code may keep raw values in registers and
//! stack frames freely during a frame.

use std::cell::Cell;

use abi::{FIRST_TAGGED, PAYLOAD_MASK, TAG_BOOL, TAG_INT, TAG_NULL, TAG_OBJ, TAG_SHIFT, TAG_STR, TAG_UNDEF};

use crate::object::{Obj, ObjKind};

// ------------------------------------------------------------------ Val

/// A NaN-boxed ActionScript value (see the `abi` crate).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[repr(transparent)]
pub struct Val(pub u64);

pub enum V<'a> {
    Undef,
    Null,
    Bool(bool),
    Int(i32),
    Num(f64),
    Str(&'a Str),
    Obj(&'a Obj),
}

impl Val {
    pub const UNDEF: Val = Val(abi::UNDEFINED);
    pub const NULL: Val = Val(abi::NULL);
    pub const TRUE: Val = Val(abi::TRUE);
    pub const FALSE: Val = Val(abi::FALSE);
    pub const NAN: Val = Val(abi::CANONICAL_NAN);

    #[inline(always)]
    pub fn int(i: i32) -> Val {
        Val(abi::int(i))
    }
    #[inline(always)]
    pub fn num(d: f64) -> Val {
        Val(abi::double(d))
    }
    /// A number value: ints stay ints when representable.
    #[inline(always)]
    pub fn number(d: f64) -> Val {
        Val::num(d)
    }
    #[inline(always)]
    pub fn uint(u: u32) -> Val {
        if u <= i32::MAX as u32 {
            Val::int(u as i32)
        } else {
            Val::num(u as f64)
        }
    }
    #[inline(always)]
    pub fn bool(b: bool) -> Val {
        Val(abi::boolean(b))
    }
    #[inline(always)]
    pub fn str(s: *mut Str) -> Val {
        debug_assert!(!s.is_null());
        Val((TAG_STR << TAG_SHIFT) | (s as u64 & PAYLOAD_MASK))
    }
    #[inline(always)]
    pub fn obj(o: *const Obj) -> Val {
        if o.is_null() {
            return Val::NULL;
        }
        Val((TAG_OBJ << TAG_SHIFT) | (o as u64 & PAYLOAD_MASK))
    }

    #[inline(always)]
    pub fn tag(self) -> u64 {
        self.0 >> TAG_SHIFT
    }
    #[inline(always)]
    pub fn is_double(self) -> bool {
        self.0 < FIRST_TAGGED
    }
    #[inline(always)]
    pub fn is_int(self) -> bool {
        self.tag() == TAG_INT
    }
    #[inline(always)]
    pub fn is_number(self) -> bool {
        self.is_double() || self.is_int()
    }
    #[inline(always)]
    pub fn is_undef(self) -> bool {
        self.0 == abi::UNDEFINED
    }
    #[inline(always)]
    pub fn is_null(self) -> bool {
        self.0 == abi::NULL
    }
    #[inline(always)]
    pub fn is_nullish(self) -> bool {
        self.0 == abi::UNDEFINED || self.0 == abi::NULL
    }
    #[inline(always)]
    pub fn is_str(self) -> bool {
        self.tag() == TAG_STR
    }
    #[inline(always)]
    pub fn is_obj(self) -> bool {
        self.tag() == TAG_OBJ
    }
    #[inline(always)]
    pub fn is_bool(self) -> bool {
        self.tag() == TAG_BOOL
    }
    #[inline(always)]
    pub fn as_f64(self) -> f64 {
        f64::from_bits(self.0)
    }
    #[inline(always)]
    pub fn as_i32(self) -> i32 {
        self.0 as u32 as i32
    }
    #[inline(always)]
    pub fn as_bool(self) -> bool {
        self.0 & 1 != 0
    }
    /// numeric value if this is a number
    #[inline(always)]
    pub fn numv(self) -> f64 {
        if self.is_int() {
            self.as_i32() as f64
        } else {
            self.as_f64()
        }
    }
    #[inline(always)]
    pub fn str_ptr(self) -> *mut Str {
        sign_extend(self.0 & PAYLOAD_MASK) as *mut Str
    }
    #[inline(always)]
    pub fn obj_ptr(self) -> *mut Obj {
        sign_extend(self.0 & PAYLOAD_MASK) as *mut Obj
    }
    /// The object, if this value is one.
    #[inline(always)]
    pub fn as_obj(self) -> Option<&'static mut Obj> {
        if self.is_obj() {
            unsafe { Some(&mut *self.obj_ptr()) }
        } else {
            None
        }
    }
    #[inline(always)]
    pub fn as_str(self) -> Option<&'static Str> {
        if self.is_str() {
            unsafe { Some(&*self.str_ptr()) }
        } else {
            None
        }
    }

    pub fn view(self) -> V<'static> {
        if self.is_double() {
            return V::Num(self.as_f64());
        }
        match self.tag() {
            TAG_INT => V::Int(self.as_i32()),
            TAG_BOOL => V::Bool(self.as_bool()),
            TAG_UNDEF => V::Undef,
            TAG_NULL => V::Null,
            TAG_STR => V::Str(unsafe { &*self.str_ptr() }),
            TAG_OBJ => V::Obj(unsafe { &*self.obj_ptr() }),
            _ => V::Undef,
        }
    }
}

#[inline(always)]
fn sign_extend(p: u64) -> u64 {
    // canonical x86-64 user addresses are below 2^47; keep the general form
    ((p << 16) as i64 >> 16) as u64
}

impl std::fmt::Debug for Val {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&crate::conv::debug_string(*self))
    }
}

// ------------------------------------------------------------------ strings

/// Immutable UTF-16 string.
pub struct Str {
    pub mark: Cell<bool>,
    pub interned: bool,
    pub chars: Box<[u16]>,
}

impl Str {
    pub fn len(&self) -> usize {
        self.chars.len()
    }
    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }
    pub fn to_string_lossy(&self) -> String {
        String::from_utf16_lossy(&self.chars)
    }
}

// ------------------------------------------------------------------ heap

thread_local! {
    /// GCCS_ALLOC_STATS: objects made per class since the last collection
    pub static ALLOCS: std::cell::RefCell<rustc_hash::FxHashMap<usize, u64>> = Default::default();
}

/// GCCS_ALLOC_STATS: print the classes most objects were made of.
pub fn print_allocs() {
    let mut v: Vec<(u64, usize)> = ALLOCS.with(|a| a.borrow_mut().drain().map(|(k, n)| (n, k)).collect());
    v.sort_unstable_by(|a, b| b.cmp(a));
    let total: u64 = v.iter().map(|x| x.0).sum();
    let top: Vec<String> = v
        .iter()
        .take(14)
        .map(|&(n, c)| {
            let name = if c == 0 { "(no class)".to_string() } else { unsafe { (*(c as *mut crate::object::ClassRt)).full_name.clone() } };
            format!("{name} {n}")
        })
        .collect();
    eprintln!("[allocs] {total} objects since last collection: {}", top.join(", "));
}

pub struct Heap {
    pub objects: Vec<*mut Obj>,
    pub strings: Vec<*mut Str>,
    pub bytes_since_gc: usize,
    pub threshold: usize,
    /// what a mark bit holds for "reached" in the last collection; the next
    /// one sets the other value, so marks are never cleared
    pub marked: bool,
    /// the lists of the last collection being split on threads of their
    /// own while the game goes on
    sweeping: Option<std::thread::JoinHandle<Swept>>,
}

/// A heap list split by a sweep: survivors, dead ones, dead ones to drop
/// on the game thread.
struct Swept {
    objects: Vec<Split<Obj>>,
    strings: Vec<Split<Str>>,
}
unsafe impl Send for Swept {}

impl Heap {
    pub fn new() -> Heap {
        Heap { objects: Vec::new(), strings: Vec::new(), bytes_since_gc: 0, threshold: 64 << 20, marked: false, sweeping: None }
    }

    pub fn alloc_obj(&mut self, o: Obj) -> *mut Obj {
        const OBJ_BYTES: usize = 104;
        // (the size before Obj was aligned, so that collections come when they did)
        self.bytes_since_gc += OBJ_BYTES + o.slots.len() * 8;
        if crate::log::env_flag!("GCCS_ALLOC_STATS") {
            ALLOCS.with(|a| *a.borrow_mut().entry(o.class as usize).or_insert(0) += 1);
        }
        // not reached, for the next collection
        o.mark.set(self.marked);
        let p = Box::into_raw(Box::new(o));
        self.objects.push(p);
        p
    }

    pub fn alloc_str(&mut self, chars: Box<[u16]>, interned: bool) -> *mut Str {
        self.bytes_since_gc += 48 + chars.len() * 2;
        let p = Box::into_raw(Box::new(Str { mark: Cell::new(self.marked), interned, chars }));
        self.strings.push(p);
        p
    }

    pub fn should_collect(&self) -> bool {
        self.bytes_since_gc >= self.threshold || crate::flash::bitmapdata::hi_pressure()
    }
}

/// Mark stack used during collection.
pub struct Marker {
    stack: Vec<*mut Obj>,
    /// marking on several threads: where spare work is shared (null when
    /// marking alone), and the stack size to offer some at next
    par: *const ParMark,
    share_at: usize,
    /// the value marks get
    want: bool,
}

/// Set a mark bit; true when it was clear (the caller then owns the
/// object's tracing). Marks may be set from several threads at once.
#[inline]
fn take_mark(c: &Cell<bool>, want: bool) -> bool {
    // a Cell<bool> is a byte, as an AtomicBool is
    let a = unsafe { &*(c as *const Cell<bool> as *const std::sync::atomic::AtomicBool) };
    a.load(std::sync::atomic::Ordering::Relaxed) != want && a.swap(want, std::sync::atomic::Ordering::Relaxed) != want
}

#[inline]
fn set_mark(c: &Cell<bool>, want: bool) {
    let a = unsafe { &*(c as *const Cell<bool> as *const std::sync::atomic::AtomicBool) };
    a.store(want, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the last collection reached `o` (for weak lists).
pub fn reached(o: *mut Obj) -> bool {
    unsafe { (*o).mark.get() == crate::vm::vm().heap.marked }
}

/// Objects waiting to be traced in a parallel marking, shared between its
/// threads: batches, and how many threads take part and how many found
/// nothing to do.
struct ParMark {
    q: std::sync::Mutex<ParQueue>,
    cv: std::sync::Condvar,
    want: bool,
    /// threads waiting for work (ParQueue::idle, readable without the lock)
    hungry: std::sync::atomic::AtomicUsize,
}

struct ParQueue {
    batches: Vec<Vec<*mut Obj>>,
    active: usize,
    idle: usize,
    done: bool,
}

/// Objects handed to the queue at a time.
const BATCH: usize = 256;

impl Marker {
    /// A marker setting marks to `want` (Heap::marked of the collection).
    pub fn new(want: bool) -> Marker {
        Marker { stack: Vec::with_capacity(4096), par: std::ptr::null(), share_at: usize::MAX, want }
    }

    #[inline]
    pub fn val(&mut self, v: Val) {
        if v.is_obj() {
            self.obj(v.obj_ptr());
        } else if v.is_str() {
            unsafe { set_mark(&(*v.str_ptr()).mark, self.want) };
        }
    }

    #[inline]
    pub fn obj(&mut self, o: *mut Obj) {
        if o.is_null() {
            return;
        }
        unsafe {
            if take_mark(&(*o).mark, self.want) {
                self.stack.push(o);
                if self.stack.len() >= self.share_at {
                    self.share();
                }
            }
        }
    }

    pub fn str(&mut self, s: *mut Str) {
        if !s.is_null() {
            unsafe { set_mark(&(*s).mark, self.want) };
        }
    }

    /// Give a batch of waiting objects to the other marking threads.
    #[cold]
    fn share(&mut self) {
        let p = unsafe { &*self.par };
        let mut q = p.q.lock().unwrap();
        if q.idle > 0 || q.batches.len() < 4 {
            let rest = self.stack.split_off(self.stack.len() - BATCH);
            q.batches.push(rest);
            drop(q);
            p.cv.notify_one();
            self.share_at = self.stack.len() + BATCH;
        } else {
            // the others are busy: ask again when this has grown more
            self.share_at = self.stack.len() + 2 * BATCH;
        }
    }

    /// Trace everything reachable from the marked objects waiting here,
    /// on the render pool when there is much to do.
    pub fn drain(&mut self) {
        // GCCS_SERIAL_GC: mark on this thread alone
        if self.stack.len() < 64 || crate::log::env_flag!("GCCS_SERIAL_GC") {
            self.drain_here();
            return;
        }
        // a little first, to have work for every thread
        let mut n = 0;
        while n < 4096 {
            let Some(o) = self.stack.pop() else { return };
            unsafe { (*o).trace(self) };
            n += 1;
        }
        let batches: Vec<Vec<*mut Obj>> = std::mem::take(&mut self.stack).chunks(BATCH).map(|c| c.to_vec()).collect();
        let par = ParMark { q: std::sync::Mutex::new(ParQueue { batches, active: 0, idle: 0, done: false }), cv: std::sync::Condvar::new(), want: self.want, hungry: std::sync::atomic::AtomicUsize::new(0) };
        struct P(*const ParMark);
        unsafe impl Sync for P {}
        impl P {
            fn get(&self) -> *const ParMark {
                self.0
            }
        }
        let pp = P(&par);
        crate::render::pool::pool().run(&|| {
            let pm = pp.get();
            let p = unsafe { &*pm };
            let mut m = Marker { stack: Vec::with_capacity(4 * BATCH), par: pm, share_at: 2 * BATCH, want: p.want };
            let t0 = crate::clock::now_ms();
            let mut traced = 0usize;
            let stats = crate::log::env_flag!("GCCS_GC_STATS");
            let report = |traced: usize| {
                if stats {
                    eprintln!("[gc] thread {:?}: traced {traced} in {:.1} ms", std::thread::current().name(), crate::clock::now_ms() - t0);
                }
            };
            let mut q = p.q.lock().unwrap();
            q.active += 1;
            loop {
                if q.done {
                    drop(q);
                    report(traced);
                    return;
                }
                if let Some(b) = q.batches.pop() {
                    drop(q);
                    m.stack = b;
                    m.share_at = m.stack.len() + BATCH;
                    traced += m.drain_here();
                    q = p.q.lock().unwrap();
                    continue;
                }
                // nothing waiting: done when every thread taking part is
                // out of work too (then nobody can add any)
                q.idle += 1;
                p.hungry.store(q.idle, std::sync::atomic::Ordering::Relaxed);
                if q.idle == q.active {
                    q.done = true;
                    p.cv.notify_all();
                    drop(q);
                    report(traced);
                    return;
                }
                q = p.cv.wait(q).unwrap();
                q.idle -= 1;
                p.hungry.store(q.idle, std::sync::atomic::Ordering::Relaxed);
            }
        });
    }

    fn drain_here(&mut self) -> usize {
        let mut n = 0;
        while let Some(o) = self.stack.pop() {
            unsafe { (*o).trace(self) };
            n += 1;
            // others waiting while this holds plenty: hand them the oldest
            // entries (pushes only offer work while a stack grows, so one
            // thread could otherwise be left with a huge array's elements)
            if n & 63 == 0 && self.stack.len() >= 2 * BATCH && !self.par.is_null() {
                let p = unsafe { &*self.par };
                if p.hungry.load(std::sync::atomic::Ordering::Relaxed) > 0 {
                    self.give_away();
                }
            }
        }
        n
    }

    /// Give batches from the bottom of the stack to idle marking threads.
    #[cold]
    fn give_away(&mut self) {
        let p = unsafe { &*self.par };
        let mut q = p.q.lock().unwrap();
        let want = q.idle.saturating_sub(q.batches.len()).min(self.stack.len() / (2 * BATCH));
        for _ in 0..want {
            let b: Vec<*mut Obj> = self.stack.drain(..BATCH).collect();
            q.batches.push(b);
        }
        drop(q);
        if want > 0 {
            p.cv.notify_all();
        }
        self.share_at = self.stack.len() + BATCH;
    }
}

/// Dead objects and strings on their way to the thread that frees them.
/// Nothing can reach them any more, so whoever has the list owns them.
struct Garbage {
    objects: Vec<Vec<*mut Obj>>,
    strings: Vec<Vec<*mut Str>>,
}
unsafe impl Send for Garbage {}

impl Garbage {
    fn free(self) {
        for o in self.objects.into_iter().flatten() {
            drop(unsafe { Box::from_raw(o) });
        }
        for s in self.strings.into_iter().flatten() {
            drop(unsafe { Box::from_raw(s) });
        }
    }

    /// Free it on a thread of its own: giving back hundreds of thousands
    /// of blocks takes tens of milliseconds, which is a game frame lost.
    fn free_later(self) {
        use std::sync::mpsc::{channel, Sender};
        thread_local! {
            static TO: Option<Sender<Garbage>> = {
                let (tx, rx) = channel::<Garbage>();
                let t = std::thread::Builder::new().name("gc-free".into()).spawn(move || rx.into_iter().for_each(Garbage::free));
                t.ok().map(|_| tx)
            };
        }
        let left = TO.with(|t| match t {
            Some(t) => t.send(self).err().map(|e| e.0),
            None => Some(self),
        });
        if let Some(g) = left {
            g.free();
        }
    }
}

/// What a piece of a heap list splits into.
struct Split<T> {
    live: Vec<*mut T>,
    dead: Vec<*mut T>,
    /// dead ones to drop on the game thread
    here: Vec<*mut T>,
}

/// Split a heap list in pieces, on threads started for it (the render
/// pool stays free for the game). `sort` says where an entry goes (0 live,
/// 1 dead, 2 dead and dropped on the game thread).
fn split_on_threads<T>(list: &[*mut T], sort: impl Fn(&T) -> u8 + Sync) -> Vec<Split<T>> {
    const PIECE: usize = 8192;
    const THREADS: usize = 4;
    let pieces: Vec<&[*mut T]> = list.chunks(PIECE).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    struct Out<T>(Vec<Option<Split<T>>>);
    unsafe impl<T> Send for Out<T> {}
    let results: Vec<Out<T>> = std::thread::scope(|sc| {
        let hs: Vec<_> = (0..THREADS)
            .map(|_| {
                let (next, pieces, sort) = (&next, &pieces, &sort);
                struct Ptrs<'a, T>(&'a [&'a [*mut T]]);
                unsafe impl<T> Send for Ptrs<'_, T> {}
                unsafe impl<T> Sync for Ptrs<'_, T> {}
                let pp = Ptrs(pieces);
                sc.spawn(move || {
                    let pp = pp;
                    let mut out = Out((0..pp.0.len()).map(|_| None).collect());
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if i >= pp.0.len() {
                            break;
                        }
                        let mut o = Split { live: Vec::with_capacity(pp.0[i].len()), dead: vec![], here: vec![] };
                        for &p in pp.0[i] {
                            match sort(unsafe { &*p }) {
                                0 => o.live.push(p),
                                1 => o.dead.push(p),
                                _ => o.here.push(p),
                            }
                        }
                        out.0[i] = Some(o);
                    }
                    out
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    // pieces in list order, whichever thread split them
    let mut merged: Vec<Option<Split<T>>> = (0..pieces.len()).map(|_| None).collect();
    for r in results {
        for (i, o) in r.0.into_iter().enumerate() {
            if o.is_some() {
                merged[i] = o;
            }
        }
    }
    merged.into_iter().map(|o| o.unwrap()).collect()
}

impl Heap {
    /// Free everything the last marking did not reach: the lists are split
    /// on threads of their own while the game goes on (marks are only
    /// read), and finished by finish_sweep. Until then the dead stay
    /// allocated, so whatever still points at them (lists pruned when they
    /// are dropped) stays safe.
    pub fn sweep(&mut self) {
        self.finish_sweep();
        let objects = std::mem::take(&mut self.objects);
        let strings = std::mem::take(&mut self.strings);
        let want = self.marked;
        self.bytes_since_gc = 0;
        crate::flash::bitmapdata::hi_collected();
        let job = move || {
            let objects = split_on_threads(&objects, |o| {
                if o.mark.get() == want {
                    return 0;
                }
                // bitmaps may be listed (per thread) until they are dropped;
                // other natives drop without side effects, on the thread
                // that frees the rest
                match &o.kind {
                    ObjKind::Native(n) if n.as_any().is::<crate::flash::bitmapdata::BmpData>() => 2,
                    ObjKind::ByteArray(_) => 2,
                    _ => 1,
                }
            });
            let strings = split_on_threads(&strings, |s| if s.mark.get() == want || s.interned { 0 } else { 1 });
            Swept { objects, strings }
        };
        // GCCS_SERIAL_GC: all of it now, on this thread
        if crate::log::env_flag!("GCCS_SERIAL_GC") {
            let sw = job();
            self.finish(sw);
            return;
        }
        struct J<F>(F);
        unsafe impl<F> Send for J<F> {}
        let j = J(job);
        self.sweeping = std::thread::Builder::new()
            .name("gc-sweep".into())
            .spawn(move || {
                let j = j;
                (j.0)()
            })
            .ok();
    }

    /// Finish the sweep under way, if its lists are split (or `wait`).
    /// Returns the objects and strings freed (0, 0 when none was).
    pub fn poll_sweep(&mut self, wait: bool) -> (usize, usize) {
        match &self.sweeping {
            Some(h) if wait || h.is_finished() => {}
            _ => return (0, 0),
        }
        let h = self.sweeping.take().unwrap();
        let sw = h.join().expect("the sweep thread failed");
        self.finish(sw)
    }

    pub fn finish_sweep(&mut self) -> (usize, usize) {
        self.poll_sweep(true)
    }

    fn finish(&mut self, sw: Swept) -> (usize, usize) {
        let t0 = crate::clock::ticks();
        // survivors first, then what was made since
        let mut objects = Vec::with_capacity(sw.objects.iter().map(|s| s.live.len()).sum::<usize>() + self.objects.len());
        let mut strings = Vec::with_capacity(sw.strings.iter().map(|s| s.live.len()).sum::<usize>() + self.strings.len());
        let mut g = Garbage { objects: vec![], strings: vec![] };
        let (mut n_obj, mut n_str, mut here) = (0, 0, 0);
        for mut s in sw.objects {
            objects.append(&mut s.live);
            here += s.here.len();
            n_obj += s.here.len() + s.dead.len();
            for o in s.here {
                drop(unsafe { Box::from_raw(o) });
            }
            g.objects.push(s.dead);
        }
        for mut s in sw.strings {
            strings.append(&mut s.live);
            n_str += s.dead.len();
            g.strings.push(s.dead);
        }
        objects.append(&mut self.objects);
        strings.append(&mut self.strings);
        self.objects = objects;
        self.strings = strings;
        g.free_later();
        if crate::log::env_flag!("GCCS_ALLOC_STATS") {
            eprintln!("[sweep] finished: {n_obj} objects, {n_str} strings freed; {here} dropped here; {:.1} ms", crate::clock::ticks_to_ms(crate::clock::ticks() - t0));
        }
        (n_obj, n_str)
    }
}
