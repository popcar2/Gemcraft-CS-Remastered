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
    pub const EXC: Val = Val(abi::EXC);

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
    pub fn opt_obj(o: Option<*mut Obj>) -> Val {
        o.map(|p| Val::obj(p)).unwrap_or(Val::NULL)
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
    pub hash: u32,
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
    pub fn eq_str(&self, s: &str) -> bool {
        self.chars.iter().copied().eq(s.encode_utf16())
    }
}

pub fn hash_u16(c: &[u16]) -> u32 {
    let mut h: u32 = 2166136261;
    for &x in c {
        h ^= x as u32;
        h = h.wrapping_mul(16777619);
    }
    h
}

// ------------------------------------------------------------------ heap

pub struct Heap {
    pub objects: Vec<*mut Obj>,
    pub strings: Vec<*mut Str>,
    pub bytes_since_gc: usize,
    pub threshold: usize,
}

impl Heap {
    pub fn new() -> Heap {
        Heap { objects: Vec::new(), strings: Vec::new(), bytes_since_gc: 0, threshold: 64 << 20 }
    }

    pub fn alloc_obj(&mut self, o: Obj) -> *mut Obj {
        self.bytes_since_gc += std::mem::size_of::<Obj>() + o.slots.len() * 8;
        let p = Box::into_raw(Box::new(o));
        self.objects.push(p);
        p
    }

    pub fn alloc_str(&mut self, chars: Box<[u16]>, interned: bool) -> *mut Str {
        self.bytes_since_gc += 48 + chars.len() * 2;
        let hash = hash_u16(&chars);
        let p = Box::into_raw(Box::new(Str { mark: Cell::new(false), interned, hash, chars }));
        self.strings.push(p);
        p
    }

    pub fn should_collect(&self) -> bool {
        self.bytes_since_gc >= self.threshold
    }
}

/// Mark stack used during collection.
pub struct Marker {
    stack: Vec<*mut Obj>,
}

impl Marker {
    pub fn new() -> Marker {
        Marker { stack: Vec::with_capacity(4096) }
    }

    #[inline]
    pub fn val(&mut self, v: Val) {
        if v.is_obj() {
            self.obj(v.obj_ptr());
        } else if v.is_str() {
            unsafe { (*v.str_ptr()).mark.set(true) };
        }
    }

    #[inline]
    pub fn obj(&mut self, o: *mut Obj) {
        if o.is_null() {
            return;
        }
        unsafe {
            if !(*o).mark.get() {
                (*o).mark.set(true);
                self.stack.push(o);
            }
        }
    }

    pub fn str(&mut self, s: *mut Str) {
        if !s.is_null() {
            unsafe { (*s).mark.set(true) };
        }
    }

    pub fn drain(&mut self) {
        while let Some(o) = self.stack.pop() {
            unsafe { (*o).trace(self) };
        }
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

/// Split a heap list on the render pool, in pieces. `sort` says where an
/// entry goes (0 live, 1 dead, 2 dead and dropped here); it is called once
/// for each, from any thread.
fn split<T>(list: &[*mut T], sort: impl Fn(&T) -> u8 + Sync) -> Vec<Split<T>> {
    use crate::render::pool::{par_for, SharedMut};
    const PIECE: usize = 8192;
    let mut out: Vec<Split<T>> = list.chunks(PIECE).map(|_| Split { live: vec![], dead: vec![], here: vec![] }).collect();
    let (to, from) = (SharedMut(out.as_mut_ptr()), SharedMut(list.as_ptr() as *mut *mut T));
    let n = list.len();
    par_for(out.len(), 1, &|range| {
        for i in range {
            // each piece is read and written by one thread
            let (o, items) = unsafe { (&mut to.slice(i, 1)[0], from.slice(i * PIECE, PIECE.min(n - i * PIECE))) };
            o.live.reserve(items.len());
            for &p in items.iter() {
                match sort(unsafe { &*p }) {
                    0 => o.live.push(p),
                    1 => o.dead.push(p),
                    _ => o.here.push(p),
                }
            }
        }
    });
    out
}

impl Heap {
    /// Free everything not marked, and clear marks on survivors.
    pub fn sweep(&mut self) -> (usize, usize) {
        let before = (self.objects.len(), self.strings.len());
        let objects = split(&self.objects, |o| {
            if o.mark.replace(false) {
                return 0;
            }
            // these may be listed elsewhere until they are dropped, or have
            // a file to close
            match o.kind {
                ObjKind::Native(_) | ObjKind::ByteArray(_) => 2,
                _ => 1,
            }
        });
        let strings = split(&self.strings, |s| if s.mark.replace(false) || s.interned { 0 } else { 1 });
        self.objects.clear();
        self.strings.clear();
        let mut g = Garbage { objects: vec![], strings: vec![] };
        for mut s in objects {
            self.objects.append(&mut s.live);
            for o in s.here {
                drop(unsafe { Box::from_raw(o) });
            }
            g.objects.push(s.dead);
        }
        for mut s in strings {
            self.strings.append(&mut s.live);
            g.strings.push(s.dead);
        }
        g.free_later();
        self.bytes_since_gc = 0;
        (before.0 - self.objects.len(), before.1 - self.strings.len())
    }
}
