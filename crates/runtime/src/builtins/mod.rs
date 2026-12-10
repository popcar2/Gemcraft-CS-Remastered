//! Native classes: the AS3 core library and the Flash/AIR API.
//!
//! Classes are defined with [`define_class`] and populated with
//! [`method`], [`getter`], [`setter`], [`smethod`], [`sconst`]... A class must
//! be fully populated before subclasses are defined, because a subclass
//! copies its base's instance traits when it is created.

pub mod array;
pub mod bytearray;
pub mod json;
pub mod math;
pub mod object;
pub mod primitives;
pub mod string;
pub mod stub;
pub mod vector;

use crate::conv::{self, RF};
use crate::gc::{Str, Val};
use crate::object::*;
use crate::vm::vm;

// ------------------------------------------------------------------ arguments

#[inline]
pub fn arg(a: &[Val], i: usize) -> Val {
    a.get(i).copied().unwrap_or(Val::UNDEF)
}

pub fn arg_num(a: &[Val], i: usize, default: f64) -> RF<f64> {
    match a.get(i) {
        None => Ok(default),
        Some(v) => conv::to_number(*v),
    }
}

pub fn arg_int(a: &[Val], i: usize, default: i32) -> RF<i32> {
    match a.get(i) {
        None => Ok(default),
        Some(v) => conv::to_int32(*v),
    }
}

pub fn arg_bool(a: &[Val], i: usize, default: bool) -> bool {
    match a.get(i) {
        None => default,
        Some(v) => conv::to_bool(*v),
    }
}

pub fn arg_string(a: &[Val], i: usize) -> RF<String> {
    conv::to_rust_string(arg(a, i))
}

/// String argument as UTF-16 (null/undefined become "null"/"undefined").
pub fn arg_str(a: &[Val], i: usize) -> RF<&'static Str> {
    Ok(unsafe { &*conv::to_str(arg(a, i))? })
}

pub fn ok_str(s: &str) -> R {
    Ok(vm().str_val(s))
}

pub fn ok_str16(c: Vec<u16>) -> R {
    Ok(Val::str(vm().new_str16(c)))
}

// ------------------------------------------------------------------ classes

pub fn make_class_object(c: *mut ClassRt) {
    let vm_ = vm();
    let slots: Box<[Val]> = unsafe { (*c).ctraits.slot_defaults.clone().into_boxed_slice() };
    let o = vm_.heap.alloc_obj(Obj {
        mark: Default::default(),
        class: vm_.core.class,
        slots,
        dynp: None,
        kind: ObjKind::Class(c),
    });
    unsafe { (*c).class_obj = o };
}

fn push_slot(o: *mut Obj, v: Val) {
    unsafe {
        let mut s = std::mem::take(&mut (*o).slots).into_vec();
        s.push(v);
        (*o).slots = s.into_boxed_slice();
    }
}

/// Define a constant on the native global object.
pub fn add_global(name: *mut Str, ns: NsId, v: Val) {
    let vm_ = vm();
    let g = vm_.native_global;
    let gc = unsafe { (*g).class };
    unsafe {
        if let Some(Binding::Slot { idx, .. }) = (*gc).itraits.find_ns(name, ns).copied() {
            (*g).slots[idx as usize] = v;
            return;
        }
        let idx = (*gc).itraits.add_slot(v, abi::K_ANY);
        (*gc).itraits.set(name, ns, Binding::Slot { idx, kind: abi::K_ANY, cnst: true });
    }
    push_slot(g, v);
}

pub fn global_function(pkg: &str, name: &'static str, f: NativeFn) {
    let vm_ = vm();
    let n = vm_.intern(name);
    let ns = vm_.ns_public_uri(pkg);
    let v = crate::props::native_function(name, f);
    add_global(n, ns, v);
}

pub fn global_const(pkg: &str, name: &str, v: Val) {
    let vm_ = vm();
    let n = vm_.intern(name);
    let ns = vm_.ns_public_uri(pkg);
    add_global(n, ns, v);
}

pub fn full_name(pkg: &str, name: &str) -> String {
    if pkg.is_empty() {
        name.to_string()
    } else {
        format!("{}::{}", pkg, name)
    }
}

/// Create a native class `pkg.name` extending `sup` and publish it globally.
pub fn define_class(pkg: &str, name: &str, sup: *mut ClassRt) -> *mut ClassRt {
    let vm_ = vm();
    let n = vm_.intern(name);
    let ns = vm_.ns_public_uri(pkg);
    let full = full_name(pkg, name);
    let c = Box::into_raw(Box::new(ClassRt::new(n, full.clone(), ns, sup)));
    vm_.all_classes.push(c);
    vm_.classes_by_name.insert(full, c);
    make_class_object(c);
    add_global(n, ns, Val::obj(unsafe { (*c).class_obj }));
    c
}

pub fn class_named(full: &str) -> *mut ClassRt {
    vm().classes_by_name.get(full).copied().unwrap_or(std::ptr::null_mut())
}

fn native_ref(name: &'static str, f: NativeFn) -> MethodRef {
    MethodRef { f: Func::Native(f, name), scope: std::ptr::null_mut() }
}

fn set_method(t: &mut Traits, name: &'static str, f: NativeFn) {
    let n = vm().intern(name);
    let m = native_ref(name, f);
    for ns in [NS_PUBLIC, NS_AS3] {
        t.set(n, ns, Binding::Method(m));
    }
}

fn set_accessor(t: &mut Traits, name: &'static str, get: Option<NativeFn>, set: Option<NativeFn>) {
    let n = vm().intern(name);
    for ns in [NS_PUBLIC, NS_AS3] {
        let (mut g, mut s) = match t.find_ns(n, ns) {
            Some(Binding::Accessor { get, set }) => (*get, *set),
            _ => (None, None),
        };
        if let Some(f) = get {
            g = Some(native_ref(name, f));
        }
        if let Some(f) = set {
            s = Some(native_ref(name, f));
        }
        t.set(n, ns, Binding::Accessor { get: g, set: s });
    }
}

pub fn method(c: *mut ClassRt, name: &'static str, f: NativeFn) {
    set_method(unsafe { &mut (*c).itraits }, name, f);
}

pub fn getter(c: *mut ClassRt, name: &'static str, f: NativeFn) {
    set_accessor(unsafe { &mut (*c).itraits }, name, Some(f), None);
}

pub fn setter(c: *mut ClassRt, name: &'static str, f: NativeFn) {
    set_accessor(unsafe { &mut (*c).itraits }, name, None, Some(f));
}

pub fn accessor(c: *mut ClassRt, name: &'static str, get: NativeFn, set: NativeFn) {
    set_accessor(unsafe { &mut (*c).itraits }, name, Some(get), Some(set));
}

pub fn smethod(c: *mut ClassRt, name: &'static str, f: NativeFn) {
    set_method(unsafe { &mut (*c).ctraits }, name, f);
}

pub fn sgetter(c: *mut ClassRt, name: &'static str, f: NativeFn) {
    set_accessor(unsafe { &mut (*c).ctraits }, name, Some(f), None);
}

pub fn saccessor(c: *mut ClassRt, name: &'static str, get: NativeFn, set: NativeFn) {
    set_accessor(unsafe { &mut (*c).ctraits }, name, Some(get), Some(set));
}

/// Static constant on a class.
pub fn sconst(c: *mut ClassRt, name: &str, v: Val) {
    let n = vm().intern(name);
    unsafe {
        let idx = (*c).ctraits.add_slot(v, abi::K_ANY);
        (*c).ctraits.set(n, NS_PUBLIC, Binding::Slot { idx, kind: abi::K_ANY, cnst: true });
        if !(*c).class_obj.is_null() {
            push_slot((*c).class_obj, v);
        }
    }
}

pub fn sconst_str(c: *mut ClassRt, name: &str, s: &str) {
    let v = Val::str(vm().intern(s));
    sconst(c, name, v);
}

// ------------------------------------------------------------------ bootstrap

pub fn install() {
    let vm_ = vm();
    // namespace ids 0 and 1 are fixed (see object::NS_PUBLIC / NS_AS3)
    let e = vm_.intern("");
    let p = vm_.ns_id(NsClass::Public, e);
    let as3 = vm_.ns_public_uri("http://adobe.com/AS3/2006/builtin");
    assert!(p == NS_PUBLIC && as3 == NS_AS3);
    vm_.names = crate::vm::Names {
        empty: e,
        length: vm_.intern("length"),
        to_string: vm_.intern("toString"),
        value_of: vm_.intern("valueOf"),
        prototype: vm_.intern("prototype"),
        constructor: vm_.intern("constructor"),
        message: vm_.intern("message"),
        name: vm_.intern("name"),
    };

    // Object, Class and the global object must exist before any class object
    let null = std::ptr::null_mut();
    let object = Box::into_raw(Box::new(ClassRt::new(vm_.intern("Object"), "Object".into(), NS_PUBLIC, null)));
    let class = Box::into_raw(Box::new(ClassRt::new(vm_.intern("Class"), "Class".into(), NS_PUBLIC, object)));
    let global = Box::into_raw(Box::new(ClassRt::new(vm_.intern("global"), "global".into(), NS_PUBLIC, null)));
    let scope = Box::into_raw(Box::new(ClassRt::new(vm_.intern("Scope"), "Scope".into(), NS_PUBLIC, null)));
    unsafe {
        (*object).sealed = false;
        (*object).builtin = Builtin::Object;
        (*class).builtin = Builtin::Class;
        (*global).sealed = false;
        (*scope).sealed = false;
    }
    vm_.all_classes.extend([object, class, global, scope]);
    vm_.core.object = object;
    vm_.core.class = class;
    vm_.core.global = global;
    vm_.core.scope = scope;
    vm_.native_global = vm_.alloc(global, ObjKind::Global(u32::MAX));
    for c in [object, class] {
        make_class_object(c);
        let n = unsafe { (*c).name };
        vm_.classes_by_name.insert(unsafe { (*c).full_name.clone() }, c);
        add_global(n, NS_PUBLIC, Val::obj(unsafe { (*c).class_obj }));
    }

    object::install();
    crate::errors::install();
    primitives::install();
    string::install();
    array::install();
    vector::install();
    math::install();
    bytearray::install();
    json::install();
    crate::flash::install();
}
