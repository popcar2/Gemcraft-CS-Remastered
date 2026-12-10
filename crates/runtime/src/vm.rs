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

#[derive(Clone, Copy, Default)]
pub struct PropCache {
    /// class pointer (instances) or class pointer | 1 (statics); 0 = empty
    pub key: usize,
    pub binding: Option<Binding>,
}

#[derive(Clone, Copy)]
pub struct FindCache {
    pub kind: u8, // 0 empty, 1 local scope depth, 2 owner object, 3 constant value
    pub depth: u32,
    pub key: usize,
    pub val: Val,
}

impl Default for FindCache {
    fn default() -> Self {
        FindCache { kind: 0, depth: 0, key: 0, val: Val::UNDEF }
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
    pub activation: *mut ClassRt,
    pub global: *mut ClassRt,
    pub scope: *mut ClassRt,
}

pub struct Names {
    pub empty: *mut Str,
    pub length: *mut Str,
    pub to_string: *mut Str,
    pub value_of: *mut Str,
    pub prototype: *mut Str,
    pub constructor: *mut Str,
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
    pub find_caches: Vec<FindCache>,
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
    pub start: std::time::Instant,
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
            find_caches: Vec::new(),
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
                activation: std::ptr::null_mut(),
                global: std::ptr::null_mut(),
                scope: std::ptr::null_mut(),
            },
            names: Names {
                empty: std::ptr::null_mut(),
                length: std::ptr::null_mut(),
                to_string: std::ptr::null_mut(),
                value_of: std::ptr::null_mut(),
                prototype: std::ptr::null_mut(),
                constructor: std::ptr::null_mut(),
                message: std::ptr::null_mut(),
                name: std::ptr::null_mut(),
            },
            native_global: std::ptr::null_mut(),
            roots: Vec::new(),
            root_hooks: Vec::new(),
            weak_hooks: Vec::new(),
            missing: FxHashSet::default(),
            start: std::time::Instant::now(),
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
        let nslots = if class.is_null() { 0 } else { unsafe { (*class).itraits.slot_count() } };
        let slots: Box<[Val]> = if nslots == 0 {
            Box::new([])
        } else {
            unsafe { (*class).itraits.slot_defaults.clone().into_boxed_slice() }
        };
        self.heap.alloc_obj(Obj { mark: Default::default(), class, slots, dynp: None, kind })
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

    pub fn collect(&mut self) -> (usize, usize) {
        let mut m = Marker::new();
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
        m.drain();
        for h in self.weak_hooks.clone() {
            h();
        }
        self.heap.sweep()
    }
}

pub fn now_ms() -> f64 {
    let v = vm();
    if let Some(t) = v.virtual_ms {
        return t;
    }
    v.start.elapsed().as_secs_f64() * 1000.0
}
