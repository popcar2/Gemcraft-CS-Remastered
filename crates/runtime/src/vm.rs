//! Global VM state.
//!
//! The ActionScript VM is single-threaded. Its state lives in one global
//! `Vm`; native functions reach it through [`vm()`] and must not keep the
//! returned reference across calls back into ActionScript.

use std::cell::UnsafeCell;

use rustc_hash::{FxHashMap, FxHashSet};

use crate::abcrt::AbcRt;
use crate::gc::{Heap, Marker, Str, Val};
use crate::object::*;

/// What a property site found last, as read by translated code
/// (abi::layout): the receiver that fits its fast path and what that
/// needs. One cache line.
#[derive(Clone, Copy)]
#[repr(C, align(64))]
pub struct PropFast {
    pub get: u64,
    pub set: u64,
    pub call: u64,
    pub slot: u64,
    pub lo: u64,
    pub span: u64,
    pub code: u64,
    pub env: u64,
}

impl Default for PropFast {
    fn default() -> Self {
        let e = abi::layout::CACHE_EMPTY;
        PropFast { get: e, set: e, call: e, slot: 0, lo: 0, span: 0, code: 0, env: 0 }
    }
}

/// A class of the game as translated code reads it (abi::layout CI_*).
#[derive(Clone, Copy)]
#[repr(C)]
pub struct ClassInfo {
    pub class: u64,
    pub obj: u64,
    pub lex: u64,
    pub scope: u64,
}

impl ClassInfo {
    /// Make the table for `sums.len()` classes and the built-in entries.
    pub fn table(vm: &mut Vm, sums: &[(u64, u64)]) {
        let none = ClassInfo { class: abi::layout::CACHE_EMPTY, obj: abi::EXC, lex: abi::EXC, scope: 0 };
        vm.class_info = vec![none; sums.len() + abi::layout::BUILTINS as usize];
        vm.slot_sums = sums.to_vec();
        let class = |c: &str| Val::obj(unsafe { (*crate::builtins::class_named(c)).class_obj }).0;
        for (which, v) in [
            (abi::layout::BUILTIN_MATH, class("Math")),
            (abi::layout::BUILTIN_NUMBER, class("Number")),
            (abi::layout::BUILTIN_GLOBAL, Val::obj(vm.native_global).0),
        ] {
            vm.class_info[sums.len() + which as usize].obj = v;
        }
    }
}

/// A built-in method as translated code calls it: `env` is one of these.
#[derive(Clone, Copy)]
pub struct NativeRef {
    f: NativeFn,
    name: &'static str,
}

extern "C" fn native_entry(env: u64, this: u64, argc: u64, argv: *const u64) -> u64 {
    let n = unsafe { &*(env as *const NativeRef) };
    crate::errors::set_native(n.name);
    let args: &[Val] = if argc == 0 { &[] } else { unsafe { std::slice::from_raw_parts(argv as *const Val, argc as usize) } };
    match (n.f)(Val(this), args) {
        Ok(v) => v.0,
        Err(_) => abi::EXC,
    }
}

/// What a property site found last, for the runtime.
#[derive(Clone, Copy)]
pub struct PropCache {
    /// class pointer (instances) or class pointer | 1 (statics); 0 = empty
    pub key: usize,
    pub binding: Option<Binding>,
    pub fast: *mut PropFast,
}

impl PropCache {
    /// Make the caches of a module's property sites.
    pub fn table(vm: &mut Vm, n: usize) {
        vm.prop_fast = vec![PropFast::default(); n];
        vm.prop_caches = vm.prop_fast.iter_mut().map(|fast| PropCache { key: 0, binding: None, fast }).collect();
    }

    /// Remember what a lookup on `v` found: `b`, in the traits of `key`
    /// (`holder`: the object whose slots they describe).
    pub fn fill(&mut self, v: Val, key: usize, holder: *mut Obj, b: Option<Binding>, own: bool) {
        self.key = key;
        self.binding = b;
        let c = unsafe { &mut *self.fast };
        *c = PropFast::default();
        if holder.is_null() || !own {
            return;
        }
        // statics: the class object itself; else any object of the class
        let fits = if key & 1 == 1 { v.0 } else { key as u64 };
        match b {
            Some(Binding::Slot { idx, kind, cnst }) if (idx as usize) < unsafe { (&(*holder).slots).len() } => {
                c.get = fits;
                c.slot = idx as u64 * 8;
                let tag = |t: u64| t << abi::TAG_SHIFT;
                (c.lo, c.span) = match kind {
                    abi::K_INT => (tag(abi::TAG_INT), tag(1)),
                    // whole numbers up to int's largest
                    abi::K_UINT => (tag(abi::TAG_INT), 1 << 31),
                    abi::K_NUMBER => (0, abi::FIRST_TAGGED),
                    abi::K_BOOLEAN => (tag(abi::TAG_BOOL), tag(1)),
                    // null or a string
                    abi::K_STRING => (tag(abi::TAG_NULL), tag(2)),
                    // null, a string or an object
                    abi::K_OBJECT => (tag(abi::TAG_NULL), tag(3)),
                    _ => (0, u64::MAX),
                };
                if !cnst {
                    c.set = fits;
                }
            }
            Some(Binding::Method(m)) => {
                if let Func::Compiled(f, _) = m.f {
                    c.call = fits;
                    c.code = f as usize as u64;
                    c.env = m.scope as u64;
                }
                // (profiled ones go through props::call_method)
                if let (Func::Native(f, name), false) = (m.f, crate::props::profile::on()) {
                    let r = vm().natives.entry(f as usize).or_insert_with(|| Box::new(NativeRef { f, name }));
                    c.call = fits;
                    c.code = native_entry as *const () as u64;
                    c.env = &**r as *const NativeRef as u64;
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
pub struct FindCache {
    /// `val` once the answer can no longer change, else EXC (read by
    /// translated code)
    pub fixed: u64,
    pub kind: u8, // 0 empty, 1 local scope depth, 2 owner object, 3 constant value
    pub depth: u32,
    pub key: usize,
    pub val: Val,
}

impl Default for FindCache {
    fn default() -> Self {
        FindCache { fixed: abi::EXC, kind: 0, depth: 0, key: 0, val: Val::UNDEF }
    }
}

/// Builtin classes the runtime needs direct access to.
pub struct Core {
    pub object: *mut ClassRt,
    pub class: *mut ClassRt,
    pub function: *mut ClassRt,
    pub array: *mut ClassRt,
    pub string: *mut ClassRt,
    pub number: *mut ClassRt,
    pub int: *mut ClassRt,
    pub uint: *mut ClassRt,
    pub boolean: *mut ClassRt,
    pub error: *mut ClassRt,
    pub vector: *mut ClassRt,
    pub vector_object: *mut ClassRt,
    pub vector_int: *mut ClassRt,
    pub vector_uint: *mut ClassRt,
    pub vector_number: *mut ClassRt,
    pub global: *mut ClassRt,
    pub scope: *mut ClassRt,
}

pub struct Names {
    pub empty: *mut Str,
    pub to_string: *mut Str,
    pub value_of: *mut Str,
    pub message: *mut Str,
    pub name: *mut Str,
}

pub struct Vm {
    pub heap: Heap,
    pub interned: FxHashMap<Box<[u16]>, *mut Str>,
    pub ns: Vec<NsInfo>,
    pub ns_map: FxHashMap<(NsClass, *mut Str), NsId>,
    pub pending: Option<Val>,
    pub abc: Option<Box<AbcRt>>,
    pub prop_caches: Vec<PropCache>,
    pub prop_fast: Vec<PropFast>,
    pub find_caches: Vec<FindCache>,
    pub class_info: Vec<ClassInfo>,
    /// the slots the translator expects (abi::slot_sum)
    pub slot_sums: Vec<(u64, u64)>,
    pub natives: FxHashMap<usize, Box<NativeRef>>,
    pub classes_by_name: FxHashMap<String, *mut ClassRt>,
    pub all_classes: Vec<*mut ClassRt>,
    pub vector_classes: FxHashMap<usize, *mut ClassRt>,
    pub core: Core,
    pub names: Names,
    /// a global object that owns native definitions (for findproperty)
    pub native_global: *mut Obj,
    pub roots: Vec<Val>,
    pub root_hooks: Vec<fn(&mut Marker)>,
    /// run after marking, before sweeping: drop unmarked entries from weak lists
    pub weak_hooks: Vec<fn()>,
    pub missing: FxHashSet<String>,
    /// fixed clock for headless and replay runs (advanced by the frame loop)
    pub virtual_ms: Option<f64>,
}

struct VmCell(UnsafeCell<Option<Vm>>);
unsafe impl Sync for VmCell {}
static VM: VmCell = VmCell(UnsafeCell::new(None));

#[inline(always)]
pub fn vm() -> &'static mut Vm {
    unsafe { (*VM.0.get()).as_mut().unwrap_unchecked() }
}

pub fn install(v: Vm) {
    unsafe { *VM.0.get() = Some(v) };
}

pub fn utf16(s: &str) -> Box<[u16]> {
    s.encode_utf16().collect::<Vec<_>>().into_boxed_slice()
}

impl Vm {
    pub fn new() -> Vm {
        Vm {
            heap: Heap::new(),
            interned: FxHashMap::default(),
            ns: Vec::new(),
            ns_map: FxHashMap::default(),
            pending: None,
            abc: None,
            prop_caches: Vec::new(),
            prop_fast: Vec::new(),
            find_caches: Vec::new(),
            class_info: Vec::new(),
            slot_sums: Vec::new(),
            natives: FxHashMap::default(),
            classes_by_name: FxHashMap::default(),
            all_classes: Vec::new(),
            vector_classes: FxHashMap::default(),
            core: Core {
                object: std::ptr::null_mut(),
                class: std::ptr::null_mut(),
                function: std::ptr::null_mut(),
                array: std::ptr::null_mut(),
                string: std::ptr::null_mut(),
                number: std::ptr::null_mut(),
                int: std::ptr::null_mut(),
                uint: std::ptr::null_mut(),
                boolean: std::ptr::null_mut(),
                error: std::ptr::null_mut(),
                vector: std::ptr::null_mut(),
                vector_object: std::ptr::null_mut(),
                vector_int: std::ptr::null_mut(),
                vector_uint: std::ptr::null_mut(),
                vector_number: std::ptr::null_mut(),
                global: std::ptr::null_mut(),
                scope: std::ptr::null_mut(),
            },
            names: Names {
                empty: std::ptr::null_mut(),
                to_string: std::ptr::null_mut(),
                value_of: std::ptr::null_mut(),
                message: std::ptr::null_mut(),
                name: std::ptr::null_mut(),
            },
            native_global: std::ptr::null_mut(),
            roots: Vec::new(),
            root_hooks: Vec::new(),
            weak_hooks: Vec::new(),
            missing: FxHashSet::default(),
            virtual_ms: None,
        }
    }

    // ---------------------------------------------------------- strings

    pub fn intern16(&mut self, c: &[u16]) -> *mut Str {
        if let Some(&s) = self.interned.get(c) {
            return s;
        }
        let b: Box<[u16]> = c.into();
        let s = self.heap.alloc_str(b.clone(), true);
        self.interned.insert(b, s);
        s
    }

    pub fn intern(&mut self, s: &str) -> *mut Str {
        let u = utf16(s);
        self.intern16(&u)
    }

    /// Interned version of an existing string (for use as a property name).
    pub fn intern_ptr(&mut self, s: *mut Str) -> *mut Str {
        unsafe {
            if (*s).interned {
                return s;
            }
            let c = (*s).chars.clone();
            self.intern16(&c)
        }
    }

    pub fn new_str16(&mut self, c: Vec<u16>) -> *mut Str {
        if c.is_empty() {
            return self.names.empty;
        }
        self.heap.alloc_str(c.into_boxed_slice(), false)
    }

    pub fn new_str(&mut self, s: &str) -> *mut Str {
        self.new_str16(s.encode_utf16().collect())
    }

    pub fn str_val(&mut self, s: &str) -> Val {
        Val::str(self.new_str(s))
    }

    // ---------------------------------------------------------- namespaces

    pub fn ns_id(&mut self, class: NsClass, uri: *mut Str) -> NsId {
        if class == NsClass::Private {
            let id = self.ns.len() as NsId;
            self.ns.push(NsInfo { class, uri });
            return id;
        }
        if let Some(&id) = self.ns_map.get(&(class, uri)) {
            return id;
        }
        let id = self.ns.len() as NsId;
        self.ns.push(NsInfo { class, uri });
        self.ns_map.insert((class, uri), id);
        id
    }

    pub fn ns_public_uri(&mut self, uri: &str) -> NsId {
        let u = self.intern(uri);
        self.ns_id(NsClass::Public, u)
    }

    // ---------------------------------------------------------- objects

    pub fn alloc(&mut self, class: *mut ClassRt, kind: ObjKind) -> *mut Obj {
        // a monster's object goes with its parts (region.rs)
        let region = class as usize == crate::fast::MONSTER_CLASS.load(std::sync::atomic::Ordering::Relaxed);
        if region {
            crate::region::enter();
        }
        let nslots = if class.is_null() { 0 } else { unsafe { (*class).itraits.slot_count() } };
        let defaults = || -> Box<[Val]> {
            if nslots == 0 {
                Box::new([])
            } else {
                unsafe { (*class).itraits.slot_defaults.clone().into_boxed_slice() }
            }
        };
        let p = if region {
            // the object first, then its slots right behind it in the slab:
            // the first slots share the object's cache lines
            let p = self.heap.alloc_obj(Obj { class, slots: Box::new([]), kind, dynp: None, mark: Default::default() });
            self.heap.bytes_since_gc += nslots * 8;
            unsafe { (*p).slots = defaults() };
            p
        } else {
            self.heap.alloc_obj(Obj { class, slots: defaults(), kind, dynp: None, mark: Default::default() })
        };
        if region {
            crate::region::leave();
        }
        p
    }

    pub fn new_object(&mut self) -> *mut Obj {
        self.alloc(self.core.object, ObjKind::Plain)
    }

    pub fn new_array(&mut self, items: Vec<Val>) -> *mut Obj {
        self.alloc(self.core.array, ObjKind::Array(items))
    }

    pub fn new_scope(&mut self, val: Val, parent: *mut Obj, with: bool) -> *mut Obj {
        self.alloc(self.core.scope, ObjKind::Scope { val, parent, with })
    }

    // ---------------------------------------------------------- exceptions

    pub fn throw(&mut self, v: Val) -> Thrown {
        self.pending = Some(v);
        Thrown
    }

    pub fn take_pending(&mut self) -> Val {
        self.pending.take().unwrap_or(Val::UNDEF)
    }

    pub fn note_missing(&mut self, what: String) {
        if self.missing.insert(what.clone()) {
            eprintln!("[runtime] not implemented: {}", what);
        }
    }

    // ---------------------------------------------------------- GC

    /// A collection: mark from the roots (the game waits), then sweep on
    /// threads of their own (Heap::sweep). Returns what the previous
    /// collection freed, if its sweep finished only now.
    pub fn collect(&mut self) -> (usize, usize) {
        // deferred work may still write into arrays the collection could free
        crate::fast::flush_anim();
        crate::fast::stop_warm();
        crate::flash::display::before_collect();
        let before = self.heap.finish_sweep();
        let t0 = crate::window::hitch_clock();
        self.heap.marked = !self.heap.marked;
        let mut m = Marker::new(self.heap.marked);
        for &c in &self.all_classes {
            unsafe { (*c).trace(&mut m) };
        }
        for &c in self.vector_classes.values() {
            unsafe { (*c).trace(&mut m) };
        }
        for f in &self.find_caches {
            m.val(f.val);
        }
        if let Some(p) = self.pending {
            m.val(p);
        }
        for v in &self.roots {
            m.val(*v);
        }
        m.obj(self.native_global);
        if let Some(abc) = &self.abc {
            abc.trace(&mut m);
        }
        for h in self.root_hooks.clone() {
            h(&mut m);
        }
        let tr = crate::window::hitch_clock();
        m.drain();
        if crate::log::env_flag!("GCCS_GC_STATS") {
            eprintln!("[gc] roots {:.1} ms, drain {:.1} ms", (tr - t0) * 1000.0, (crate::window::hitch_clock() - tr) * 1000.0);
        }
        let t1 = crate::window::hitch_clock();
        for h in self.weak_hooks.clone() {
            h();
        }
        let (n_obj, n_str) = (self.heap.objects.len(), self.heap.strings.len());
        self.heap.sweep();
        let t2 = crate::window::hitch_clock();
        if crate::log::env_flag!("GCCS_ALLOC_STATS") {
            crate::gc::print_allocs();
        }
        let ms = |a: f64, b: f64| (b - a) * 1000.0;
        crate::window::hitch(&format!("collecting among {n_obj} objects, {n_str} strings: marking {:.1} ms, total", ms(t0, t1)), 0, ms(t0, t2));
        before
    }

    /// A whole collection, waiting for its sweep: what it freed.
    pub fn collect_now(&mut self) -> (usize, usize) {
        self.collect();
        self.heap.finish_sweep()
    }
}

pub fn now_ms() -> f64 {
    let v = vm();
    if let Some(t) = v.virtual_ms {
        return t;
    }
    crate::clock::now_ms()
}
