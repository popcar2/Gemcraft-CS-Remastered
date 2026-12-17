//! Object model: namespaces, multinames, traits, classes and objects.

use std::any::Any;
use std::cell::Cell;

use rustc_hash::FxHashMap;
use smallvec::SmallVec;

use crate::gc::{Marker, Str, Val};

// ------------------------------------------------------------------ namespaces

pub type NsId = u32;
pub const NS_PUBLIC: NsId = 0;
pub const NS_AS3: NsId = 1;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum NsClass {
    /// package, namespace and explicit namespaces: identity is the uri
    Public,
    Internal,
    Protected,
    StaticProtected,
    /// private namespaces are unique per ABC entry
    Private,
}

pub struct NsInfo {
    pub class: NsClass,
    pub uri: *mut Str,
}

// ------------------------------------------------------------------ multinames

#[derive(Clone, Debug)]
pub enum NsSpec {
    One(NsId),
    Set(Box<[NsId]>),
}

impl NsSpec {
    #[inline]
    pub fn contains(&self, n: NsId) -> bool {
        match self {
            NsSpec::One(x) => *x == n,
            NsSpec::Set(s) => s.contains(&n),
        }
    }
    pub fn has_public(&self) -> bool {
        self.contains(NS_PUBLIC)
    }
}

#[derive(Clone, Debug)]
pub struct Mn {
    /// interned name, or null when supplied at runtime
    pub name: *mut Str,
    pub ns: NsSpec,
    /// TypeName (Vector.<T>): ABC multiname indices
    pub type_base: u32,
    pub type_param: u32,
}

impl Mn {
    pub fn name_str(&self) -> String {
        if self.name.is_null() {
            "<runtime>".into()
        } else {
            unsafe { (*self.name).to_string_lossy() }
        }
    }
}

// ------------------------------------------------------------------ functions

pub type R = Result<Val, Thrown>;

/// An ActionScript exception is pending in the VM.
#[derive(Debug, Clone, Copy)]
pub struct Thrown;

pub type CompiledFn = unsafe extern "C" fn(env: u64, this: u64, argc: u64, argv: *const u64) -> u64;
pub type NativeFn = fn(this: Val, args: &[Val]) -> R;

#[derive(Clone, Copy)]
pub enum Func {
    Compiled(CompiledFn, u32),
    Native(NativeFn, &'static str),
    /// interface/abstract methods: no body
    Abstract(u32),
}

#[derive(Clone, Copy)]
pub struct MethodRef {
    pub f: Func,
    /// outer scope passed as `env` (a Scope object, or null)
    pub scope: *mut Obj,
}

#[derive(Clone, Copy)]
pub enum Binding {
    Slot { idx: u32, kind: u8, cnst: bool },
    Method(MethodRef),
    Accessor { get: Option<MethodRef>, set: Option<MethodRef> },
}

// ------------------------------------------------------------------ traits

#[derive(Clone, Default)]
pub struct Traits {
    pub by_name: FxHashMap<*mut Str, SmallVec<[(NsId, Binding); 1]>>,
    pub slot_defaults: Vec<Val>,
    pub slot_kinds: Vec<u8>,
    /// where slot i (as the ABC numbers them) is, when not at i: see
    /// abcrt::hot_first
    pub perm: Vec<u32>,
}

impl Traits {
    /// The place of slot `i` as the ABC numbers them (getslot / setslot).
    #[inline]
    pub fn place(&self, i: usize) -> usize {
        self.perm.get(i).map_or(i, |&p| p as usize)
    }

    #[inline]
    pub fn slot_count(&self) -> usize {
        self.slot_defaults.len()
    }

    pub fn find_ns(&self, name: *mut Str, ns: NsId) -> Option<&Binding> {
        self.by_name.get(&name)?.iter().find(|(n, _)| *n == ns).map(|(_, b)| b)
    }

    pub fn find(&self, name: *mut Str, spec: &NsSpec) -> Option<&Binding> {
        let v = self.by_name.get(&name)?;
        match spec {
            NsSpec::One(n) => v.iter().find(|(x, _)| x == n).map(|(_, b)| b),
            NsSpec::Set(set) => {
                for n in set.iter() {
                    if let Some((_, b)) = v.iter().find(|(x, _)| x == n) {
                        return Some(b);
                    }
                }
                None
            }
        }
    }

    pub fn set(&mut self, name: *mut Str, ns: NsId, b: Binding) {
        let v = self.by_name.entry(name).or_default();
        if let Some(e) = v.iter_mut().find(|(x, _)| *x == ns) {
            e.1 = b;
        } else {
            v.push((ns, b));
        }
    }

    pub fn add_slot(&mut self, default: Val, kind: u8) -> u32 {
        self.slot_defaults.push(default);
        self.slot_kinds.push(kind);
        (self.slot_defaults.len() - 1) as u32
    }

    pub fn trace(&self, m: &mut Marker) {
        for v in &self.slot_defaults {
            m.val(*v);
        }
        for entries in self.by_name.values() {
            for (_, b) in entries {
                match b {
                    Binding::Method(r) => m.obj(r.scope),
                    Binding::Accessor { get, set } => {
                        if let Some(r) = get {
                            m.obj(r.scope);
                        }
                        if let Some(r) = set {
                            m.obj(r.scope);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

// ------------------------------------------------------------------ classes

pub type AllocFn = fn(*mut ClassRt) -> ObjKind;

pub struct ClassRt {
    pub name: *mut Str,
    pub full_name: String,
    pub sup: *mut ClassRt,
    pub interfaces: Vec<*mut ClassRt>,
    pub is_interface: bool,
    pub sealed: bool,
    pub protected_ns: Option<NsId>,
    pub itraits: Traits,
    pub ctraits: Traits,
    pub class_obj: *mut Obj,
    /// scope for instance and static methods: the class object over its captured chain
    pub scope: *mut Obj,
    pub iinit: Option<MethodRef>,
    pub native_ctor: Option<NativeFn>,
    pub call_fn: Option<NativeFn>,
    pub alloc: Option<AllocFn>,
    pub abc_index: Option<u32>,
    /// Vector.<T>: element class (null = Object/*) and coercion kind
    pub vector_of: Option<(*mut ClassRt, u8)>,
    /// marker so native code can identify builtin kinds quickly
    pub builtin: Builtin,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Builtin {
    None,
    Object,
    Class,
    Function,
    Array,
    String,
    Number,
    Int,
    Uint,
    Boolean,
    Vector,
}

impl ClassRt {
    pub fn new(name: *mut Str, full_name: String, _ns: NsId, sup: *mut ClassRt) -> ClassRt {
        let (itraits, alloc, sealed, interfaces) = if sup.is_null() {
            (Traits::default(), None, true, vec![])
        } else {
            unsafe { ((*sup).itraits.clone(), (*sup).alloc, true, (*sup).interfaces.clone()) }
        };
        ClassRt {
            name,
            full_name,
            sup,
            interfaces,
            is_interface: false,
            sealed,
            protected_ns: None,
            itraits,
            ctraits: Traits::default(),
            class_obj: std::ptr::null_mut(),
            scope: std::ptr::null_mut(),
            iinit: None,
            native_ctor: None,
            call_fn: None,
            alloc,
            abc_index: None,
            vector_of: None,
            builtin: Builtin::None,
        }
    }

    pub fn is_subclass_of(&self, other: *const ClassRt) -> bool {
        let mut c: *const ClassRt = self;
        while !c.is_null() {
            if c == other {
                return true;
            }
            c = unsafe { (*c).sup };
        }
        self.interfaces.iter().any(|&i| i as *const _ == other)
    }

    pub fn trace(&self, m: &mut Marker) {
        m.obj(self.class_obj);
        m.obj(self.scope);
        m.str(self.name);
        self.itraits.trace(m);
        self.ctraits.trace(m);
        if let Some(r) = &self.iinit {
            m.obj(r.scope);
        }
    }
}

// ------------------------------------------------------------------ objects

#[derive(Default)]
pub struct DynProps {
    pub keys: Vec<*mut Str>,
    pub vals: Vec<Val>,
    pub index: FxHashMap<*mut Str, u32>,
}

impl DynProps {
    pub fn get(&self, k: *mut Str) -> Option<Val> {
        self.index.get(&k).map(|&i| self.vals[i as usize])
    }
    pub fn set(&mut self, k: *mut Str, v: Val) {
        if let Some(&i) = self.index.get(&k) {
            self.vals[i as usize] = v;
        } else {
            self.index.insert(k, self.keys.len() as u32);
            self.keys.push(k);
            self.vals.push(v);
        }
    }
    pub fn delete(&mut self, k: *mut Str) -> bool {
        match self.index.remove(&k) {
            None => false,
            Some(i) => {
                let i = i as usize;
                self.keys.remove(i);
                self.vals.remove(i);
                for v in self.index.values_mut() {
                    if *v as usize > i {
                        *v -= 1;
                    }
                }
                true
            }
        }
    }
}

/// Native payload for flash.* objects (display objects, bitmaps, sounds...).
pub trait NativeData: Any {
    fn trace(&self, _m: &mut Marker) {}
    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
}

#[macro_export]
macro_rules! native_any {
    () => {
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
            self
        }
    };
}

pub struct FuncObj {
    pub method: MethodRef,
    pub bound_this: Option<Val>,
}

/// `items` first: translated code reads it (abi::layout)
#[repr(C)]
pub struct VectorData {
    pub items: Vec<Val>,
    pub fixed: bool,
    pub kind: u8,
}

/// Array and Vector are read by translated code (abi::layout).
#[repr(C)]
pub enum ObjKind {
    Plain,
    Array(Vec<Val>),
    Vector(VectorData),
    Function(FuncObj),
    Class(*mut ClassRt),
    Activation,
    Global,
    Scope { val: Val, parent: *mut Obj, with: bool },
    Error,
    ByteArray(crate::builtins::bytearray::ByteArrayData),
    Native(Box<dyn NativeData>),
}

/// The order of the fields is part of the contract with translated code
/// (abi::layout, checked by loader::check_layout). Aligned to a cache line:
/// all that is read on the way to a slot or an element (class, slots,
/// kind, an Array's elements) is in the object's first line.
#[repr(C, align(64))]
pub struct Obj {
    pub class: *mut ClassRt,
    pub slots: Box<[Val]>,
    pub kind: ObjKind,
    pub dynp: Option<Box<DynProps>>,
    pub mark: Cell<bool>,
}

impl Obj {
    pub fn trace(&self, m: &mut Marker) {
        for v in self.slots.iter() {
            m.val(*v);
        }
        if let Some(d) = &self.dynp {
            for k in &d.keys {
                m.str(*k);
            }
            for v in &d.vals {
                m.val(*v);
            }
        }
        match &self.kind {
            ObjKind::Array(a) => a.iter().for_each(|v| m.val(*v)),
            ObjKind::Vector(v) => v.items.iter().for_each(|x| m.val(*x)),
            ObjKind::Function(f) => {
                m.obj(f.method.scope);
                if let Some(t) = f.bound_this {
                    m.val(t);
                }
            }
            ObjKind::Scope { val, parent, .. } => {
                m.val(*val);
                m.obj(*parent);
            }
            ObjKind::Native(n) => n.trace(m),
            // classes are traced from the VM's class table (they are never freed)
            _ => {}
        }
    }

    #[inline]
    pub fn class(&self) -> &'static mut ClassRt {
        unsafe { &mut *self.class }
    }

    pub fn native<T: 'static>(&self) -> Option<&T> {
        match &self.kind {
            ObjKind::Native(n) => n.as_any().downcast_ref::<T>(),
            _ => None,
        }
    }

    pub fn native_mut<T: 'static>(&mut self) -> Option<&mut T> {
        match &mut self.kind {
            ObjKind::Native(n) => n.as_any_mut().downcast_mut::<T>(),
            _ => None,
        }
    }

    pub fn get_dyn(&self, k: *mut Str) -> Option<Val> {
        self.dynp.as_ref().and_then(|d| d.get(k))
    }

    pub fn set_dyn(&mut self, k: *mut Str, v: Val) {
        self.dynp.get_or_insert_with(Default::default).set(k, v);
    }
}
