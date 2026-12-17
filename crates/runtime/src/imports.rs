//! Runtime entry points called by generated code (see `abi::for_each_import!`).
//!
//! Every function takes and returns 64-bit words. A function that can throw
//! returns `abi::EXC` with the exception held in `Vm::pending`.

#![allow(clippy::missing_safety_doc)]

use crate::abcrt::{self, abc};
use crate::conv;
use crate::errors::{throw_error, ErrKind};
use crate::gc::{Str, Val};
use crate::object::*;
use crate::props;
use crate::vm::{vm, FindCache, PropCache};

#[inline(always)]
fn ret(r: R) -> u64 {
    match r {
        Ok(v) => v.0,
        Err(_) => abi::EXC,
    }
}

#[inline(always)]
fn mn(i: u64) -> &'static Mn {
    unsafe { abc().mns.get_unchecked(i as usize) }
}

#[inline(always)]
fn pcache(i: u64) -> &'static mut PropCache {
    unsafe { &mut *vm().prop_caches.as_mut_ptr().add(i as usize) }
}

#[inline(always)]
fn fcache(i: u64) -> &'static mut FindCache {
    unsafe { &mut *vm().find_caches.as_mut_ptr().add(i as usize) }
}

#[inline(always)]
fn vals<'a>(p: u64, n: u64) -> &'a [Val] {
    if n == 0 {
        return &[];
    }
    unsafe { std::slice::from_raw_parts(p as *const Val, n as usize) }
}

fn rt_key(name: Val) -> conv::RF<*mut Str> {
    let s = conv::to_str(name)?;
    Ok(vm().intern_ptr(s))
}

pub mod f {
    use super::*;

    pub extern "C" fn get_prop(obj: u64, m: u64, cache: u64) -> u64 {
        let m = mn(m);
        ret(props::get_named(Val(obj), m.name, &m.ns, Some(pcache(cache))))
    }
    pub extern "C" fn get_prop_rt(obj: u64, m: u64, name: u64) -> u64 {
        ret(props::get_rt(Val(obj), &mn(m).ns, Val(name)))
    }
    pub extern "C" fn set_prop(obj: u64, m: u64, val: u64, cache: u64) -> u64 {
        let m = mn(m);
        ret(props::set_named(Val(obj), m.name, &m.ns, Val(val), Some(pcache(cache)), false).map(|_| Val::UNDEF))
    }
    pub extern "C" fn set_prop_rt(obj: u64, m: u64, name: u64, val: u64) -> u64 {
        ret(props::set_rt(Val(obj), &mn(m).ns, Val(name), Val(val), false).map(|_| Val::UNDEF))
    }
    pub extern "C" fn init_prop(obj: u64, m: u64, val: u64, cache: u64) -> u64 {
        let m = mn(m);
        ret(props::set_named(Val(obj), m.name, &m.ns, Val(val), Some(pcache(cache)), true).map(|_| Val::UNDEF))
    }
    pub extern "C" fn init_prop_rt(obj: u64, m: u64, name: u64, val: u64) -> u64 {
        ret(props::set_rt(Val(obj), &mn(m).ns, Val(name), Val(val), true).map(|_| Val::UNDEF))
    }
    pub extern "C" fn delete_prop(obj: u64, m: u64) -> u64 {
        ret(props::delete_named(Val(obj), mn(m).name).map(Val::bool))
    }
    pub extern "C" fn delete_prop_rt(obj: u64, _m: u64, name: u64) -> u64 {
        let o = Val(obj);
        if let (Some(ob), Some(i)) = (o.as_obj(), index_of(Val(name))) {
            if let ObjKind::Array(a) = &mut ob.kind {
                if (i as usize) < a.len() {
                    a[i as usize] = Val::UNDEF;
                }
                return Val::TRUE.0;
            }
        }
        ret(rt_key(Val(name)).and_then(|k| props::delete_named(o, k)).map(Val::bool))
    }
    pub extern "C" fn call_prop(obj: u64, m: u64, argc: u64, argv: u64, cache: u64) -> u64 {
        let m = mn(m);
        ret(props::call_named(Val(obj), m.name, &m.ns, vals(argv, argc), Some(pcache(cache))))
    }
    pub extern "C" fn call_prop_rt(obj: u64, m: u64, name: u64, argc: u64, argv: u64) -> u64 {
        let o = Val(obj);
        let r = props::get_rt(o, &mn(m).ns, Val(name)).and_then(|f| props::call_value(f, o, vals(argv, argc)));
        ret(r)
    }
    pub extern "C" fn construct_prop(obj: u64, m: u64, argc: u64, argv: u64, cache: u64) -> u64 {
        let m = mn(m);
        let r = props::get_named(Val(obj), m.name, &m.ns, Some(pcache(cache)))
            .and_then(|c| props::construct_value(c, vals(argv, argc)));
        ret(r)
    }
    pub extern "C" fn construct_prop_rt(obj: u64, m: u64, name: u64, argc: u64, argv: u64) -> u64 {
        let r = props::get_rt(Val(obj), &mn(m).ns, Val(name)).and_then(|c| props::construct_value(c, vals(argv, argc)));
        ret(r)
    }
    pub extern "C" fn find_prop(sc: u64, n: u64, env: u64, m: u64, strict: u64, cache: u64) -> u64 {
        let m = mn(m);
        ret(props::find_property(vals(sc, n), env as *mut Obj, m.name, &m.ns, strict != 0, Some(fcache(cache))))
    }
    pub extern "C" fn find_prop_rt(sc: u64, n: u64, env: u64, m: u64, name: u64, strict: u64) -> u64 {
        let r = rt_key(Val(name))
            .and_then(|k| props::find_property(vals(sc, n), env as *mut Obj, k, &mn(m).ns, strict != 0, None));
        ret(r)
    }
    pub extern "C" fn get_lex(sc: u64, n: u64, env: u64, m: u64, cache: u64) -> u64 {
        ret(props::get_lex(vals(sc, n), env as *mut Obj, mn(m), fcache(cache)))
    }
    pub extern "C" fn get_super(obj: u64, cls: u64, m: u64) -> u64 {
        let m = mn(m);
        let o = Val(obj);
        let r = super_binding(cls, m).and_then(|b| match b {
            Some(b) => props::read_binding(o, o.as_obj().map(|x| x as *mut Obj).unwrap_or(std::ptr::null_mut()), &b),
            None => props::get_named(o, m.name, &m.ns, None),
        });
        ret(r)
    }
    pub extern "C" fn set_super(obj: u64, cls: u64, m: u64, val: u64) -> u64 {
        let m = mn(m);
        let o = Val(obj);
        let r = super_binding(cls, m).and_then(|b| match b {
            Some(b) => props::write_binding(
                o,
                o.as_obj().map(|x| x as *mut Obj).unwrap_or(std::ptr::null_mut()),
                &b,
                Val(val),
                false,
            ),
            None => props::set_named(o, m.name, &m.ns, Val(val), None, false),
        });
        ret(r.map(|_| Val::UNDEF))
    }
    pub extern "C" fn call_super(obj: u64, cls: u64, m: u64, argc: u64, argv: u64) -> u64 {
        let m = mn(m);
        let o = Val(obj);
        let args = vals(argv, argc);
        let r = super_binding(cls, m).and_then(|b| match b {
            Some(Binding::Method(mr)) => props::call_method(&mr, o, args),
            Some(b) => {
                let h = o.as_obj().map(|x| x as *mut Obj).unwrap_or(std::ptr::null_mut());
                props::read_binding(o, h, &b).and_then(|f| props::call_value(f, o, args))
            }
            None => Err(throw_error(
                ErrKind::Reference,
                &format!("Error #1070: Method {} not found on super.", m.name_str()),
            )),
        });
        ret(r)
    }
    pub extern "C" fn construct_super(obj: u64, cls: u64, argc: u64, argv: u64) -> u64 {
        let c = abc().classes[cls as usize];
        let sup = unsafe { (*c).sup };
        ret(props::construct_super(Val(obj), sup, vals(argv, argc)).map(|_| Val::UNDEF))
    }
    pub extern "C" fn call(func: u64, this: u64, argc: u64, argv: u64) -> u64 {
        ret(props::call_value(Val(func), Val(this), vals(argv, argc)))
    }
    pub extern "C" fn construct(ctor: u64, argc: u64, argv: u64) -> u64 {
        ret(props::construct_value(Val(ctor), vals(argv, argc)))
    }
    pub extern "C" fn get_slot(obj: u64, slot: u64) -> u64 {
        match Val(obj).as_obj() {
            Some(o) => match o.slots.get(match o.kind {
                ObjKind::Class(_) => slot as usize - 1,
                _ if o.class.is_null() => slot as usize - 1,
                _ => o.class().itraits.place(slot as usize - 1),
            }) {
                Some(v) => v.0,
                None => ret(Err(throw_error(ErrKind::Reference, "Error #1065: slot out of range"))),
            },
            None => ret(Err(throw_error(
                ErrKind::Type,
                "Error #1009: Cannot access a property or method of a null object reference.",
            ))),
        }
    }
    pub extern "C" fn set_slot(obj: u64, slot: u64, val: u64) -> u64 {
        let o = match Val(obj).as_obj() {
            Some(o) => o,
            None => {
                return ret(Err(throw_error(
                    ErrKind::Type,
                    "Error #1009: Cannot access a property or method of a null object reference.",
                )))
            }
        };
        let mut i = slot as usize - 1;
        if !o.class.is_null() && !matches!(o.kind, ObjKind::Class(_)) {
            i = o.class().itraits.place(i);
        }
        let kind = match o.kind {
            ObjKind::Class(c) => unsafe { (&(*c).ctraits.slot_kinds).get(i).copied() },
            _ if o.class.is_null() => None,
            _ => o.class().itraits.slot_kinds.get(i).copied(),
        }
        .unwrap_or(abi::K_ANY);
        match conv::coerce_kind(Val(val), kind) {
            Ok(v) => {
                if let Some(s) = o.slots.get_mut(i) {
                    *s = v;
                }
                Val::UNDEF.0
            }
            Err(_) => abi::EXC,
        }
    }
    pub extern "C" fn global_scope(sc: u64, n: u64, env: u64) -> u64 {
        props::global_scope(vals(sc, n), env as *mut Obj).0
    }
    pub extern "C" fn outer_scope(env: u64, index: u64) -> u64 {
        props::outer_scope(env as *mut Obj, index as u32).0
    }
    pub extern "C" fn new_object(kv: u64, pairs: u64) -> u64 {
        let kv = vals(kv, pairs * 2);
        let o = vm().new_object();
        for p in kv.chunks(2) {
            match rt_key(p[0]) {
                Ok(k) => unsafe { (*o).set_dyn(k, p[1]) },
                Err(_) => return abi::EXC,
            }
        }
        Val::obj(o).0
    }
    pub extern "C" fn new_array(p: u64, count: u64) -> u64 {
        Val::obj(vm().new_array(vals(p, count).to_vec())).0
    }
    pub extern "C" fn new_activation(method: u64) -> u64 {
        let c = abcrt::activation_class(method as u32);
        Val::obj(vm().alloc(c, ObjKind::Activation)).0
    }
    pub extern "C" fn new_catch(method: u64, exc: u64) -> u64 {
        let c = abcrt::catch_class(method as u32, exc as u32);
        Val::obj(vm().alloc(c, ObjKind::Activation)).0
    }
    pub extern "C" fn new_function(method: u64, sc: u64, n: u64, env: u64) -> u64 {
        let scope = abcrt::chain(env as *mut Obj, unsafe { std::slice::from_raw_parts(sc as *const u64, n as usize) });
        let m = MethodRef { f: abc().methods[method as usize], scope };
        Val::obj(props::make_closure(m, None)).0
    }
    pub extern "C" fn new_class(cls: u64, base: u64, sc: u64, n: u64, env: u64) -> u64 {
        let scope = abcrt::chain(env as *mut Obj, unsafe { std::slice::from_raw_parts(sc as *const u64, n as usize) });
        ret(abcrt::new_class(cls as u32, Val(base), scope))
    }
    pub extern "C" fn apply_type(base: u64, argc: u64, argv: u64) -> u64 {
        let args = vals(argv, argc);
        let b = props::class_of_value(Val(base));
        if b != vm().core.vector || args.len() != 1 {
            return ret(Err(throw_error(ErrKind::Type, "Error #1127: Type application attempted on a non-parameterized type.")));
        }
        let p = props::class_of_value(args[0]);
        let c = crate::builtins::vector::vector_class(p);
        Val::obj(unsafe { (*c).class_obj }).0
    }
    pub extern "C" fn add(a: u64, b: u64) -> u64 {
        ret(conv::add(Val(a), Val(b)))
    }
    pub extern "C" fn to_number(v: u64) -> u64 {
        ret(conv::to_number(Val(v)).map(Val::num))
    }
    pub extern "C" fn to_int(v: u64) -> u64 {
        ret(conv::to_int32(Val(v)).map(Val::int))
    }
    pub extern "C" fn to_bool(v: u64) -> u64 {
        conv::to_bool(Val(v)) as u64
    }
    pub extern "C" fn to_string(v: u64) -> u64 {
        ret(conv::to_str(Val(v)).map(Val::str))
    }
    pub extern "C" fn coerce_string(v: u64) -> u64 {
        ret(conv::coerce_str(Val(v)))
    }
    pub extern "C" fn coerce_kind(v: u64, kind: u64) -> u64 {
        ret(conv::coerce_kind(Val(v), kind as u8))
    }
    pub extern "C" fn convert_o(v: u64) -> u64 {
        let x = Val(v);
        if x.is_nullish() {
            return ret(Err(throw_error(
                ErrKind::Type,
                "Error #1009: Cannot access a property or method of a null object reference.",
            )));
        }
        v
    }
    pub extern "C" fn fmod(a: u64, b: u64) -> u64 {
        Val::num(f64::from_bits(a) % f64::from_bits(b)).0
    }
    pub extern "C" fn math_sin(x: u64) -> u64 {
        Val::num(libm::sin(f64::from_bits(x))).0
    }
    pub extern "C" fn math_cos(x: u64) -> u64 {
        Val::num(libm::cos(f64::from_bits(x))).0
    }
    pub extern "C" fn math_tan(x: u64) -> u64 {
        Val::num(libm::tan(f64::from_bits(x))).0
    }
    pub extern "C" fn math_asin(x: u64) -> u64 {
        Val::num(libm::asin(f64::from_bits(x))).0
    }
    pub extern "C" fn math_acos(x: u64) -> u64 {
        Val::num(libm::acos(f64::from_bits(x))).0
    }
    pub extern "C" fn math_atan(x: u64) -> u64 {
        Val::num(libm::atan(f64::from_bits(x))).0
    }
    pub extern "C" fn math_atan2(y: u64, x: u64) -> u64 {
        Val::num(libm::atan2(f64::from_bits(y), f64::from_bits(x))).0
    }
    pub extern "C" fn math_pow(x: u64, y: u64) -> u64 {
        Val::num(crate::builtins::math::pow(f64::from_bits(x), f64::from_bits(y))).0
    }
    pub extern "C" fn math_exp(x: u64) -> u64 {
        Val::num(libm::exp(f64::from_bits(x))).0
    }
    pub extern "C" fn math_log(x: u64) -> u64 {
        Val::num(libm::log(f64::from_bits(x))).0
    }
    pub extern "C" fn math_random() -> u64 {
        Val::num(crate::builtins::math::random()).0
    }
    pub extern "C" fn equals(a: u64, b: u64) -> u64 {
        match conv::equals(Val(a), Val(b)) {
            Ok(r) => r as u64,
            Err(_) => abi::EXC,
        }
    }
    pub extern "C" fn strict_equals(a: u64, b: u64) -> u64 {
        conv::strict_equals(Val(a), Val(b)) as u64
    }
    pub extern "C" fn less_than(a: u64, b: u64) -> u64 {
        conv::less_than(Val(a), Val(b)).unwrap_or(abi::EXC)
    }
    pub extern "C" fn type_of(v: u64) -> u64 {
        Val::str(vm().intern(conv::type_of(Val(v)))).0
    }
    pub extern "C" fn instance_of(v: u64, ctor: u64) -> u64 {
        let c = props::class_of_value(Val(ctor));
        let x = Val(v);
        Val::bool(!c.is_null() && x.is_obj() && props::is_type(x, c)).0
    }
    pub extern "C" fn is_type(v: u64, m: u64) -> u64 {
        ret(abcrt::resolve_class(m as u32).map(|c| Val::bool(props::is_type(Val(v), c))))
    }
    pub extern "C" fn is_type_late(v: u64, ctor: u64) -> u64 {
        let c = props::class_of_value(Val(ctor));
        if c.is_null() {
            return ret(Err(throw_error(ErrKind::Type, "Error #1041: The right-hand side of operator must be a class.")));
        }
        Val::bool(props::is_type(Val(v), c)).0
    }
    pub extern "C" fn as_type(v: u64, m: u64) -> u64 {
        ret(abcrt::resolve_class(m as u32).map(|c| if props::is_type(Val(v), c) { Val(v) } else { Val::NULL }))
    }
    pub extern "C" fn as_type_late(v: u64, ctor: u64) -> u64 {
        let c = props::class_of_value(Val(ctor));
        if c.is_null() {
            return ret(Err(throw_error(ErrKind::Type, "Error #1041: The right-hand side of operator must be a class.")));
        }
        if props::is_type(Val(v), c) {
            v
        } else {
            Val::NULL.0
        }
    }
    pub extern "C" fn in_(name: u64, obj: u64) -> u64 {
        let o = Val(obj);
        if let (Some(ob), Some(i)) = (o.as_obj(), index_of(Val(name))) {
            match &ob.kind {
                ObjKind::Array(a) => return Val::bool((i as usize) < a.len()).0,
                ObjKind::Vector(v) => return Val::bool((i as usize) < v.items.len()).0,
                _ => {}
            }
        }
        ret(rt_key(Val(name)).map(|k| Val::bool(props::has_property(o, k))))
    }
    pub extern "C" fn has_next(obj: u64, index: u64) -> u64 {
        let o = Val(obj);
        let i = Val(index).as_i32().max(0) as u32;
        Val::int(o.as_obj().and_then(|x| enum_next(x, i)).unwrap_or(0) as i32).0
    }
    pub extern "C" fn has_next2(obj_ptr: u64, index_ptr: u64) -> u64 {
        unsafe {
            let po = obj_ptr as *mut u64;
            let pi = index_ptr as *mut u64;
            let o = Val(*po);
            let i = conv::to_int32(Val(*pi)).unwrap_or(0).max(0) as u32;
            match o.as_obj().and_then(|x| enum_next(x, i)) {
                Some(n) => {
                    *pi = Val::int(n as i32).0;
                    Val::TRUE.0
                }
                None => {
                    *po = Val::NULL.0;
                    *pi = Val::int(0).0;
                    Val::FALSE.0
                }
            }
        }
    }
    pub extern "C" fn next_name(obj: u64, index: u64) -> u64 {
        let i = Val(index).as_i32().max(1) as usize;
        match Val(obj).as_obj() {
            Some(o) => {
                let l = elem_count(o);
                if i <= l {
                    if matches!(o.kind, ObjKind::Vector(_)) {
                        return Val::int(i as i32 - 1).0;
                    }
                    return vm().str_val(&(i - 1).to_string()).0;
                }
                o.dynp.as_ref().and_then(|d| d.keys.get(i - l - 1)).map(|k| Val::str(*k)).unwrap_or(Val::UNDEF).0
            }
            None => Val::UNDEF.0,
        }
    }
    pub extern "C" fn next_value(obj: u64, index: u64) -> u64 {
        let i = Val(index).as_i32().max(1) as usize;
        match Val(obj).as_obj() {
            Some(o) => {
                let l = elem_count(o);
                if i <= l {
                    return match &o.kind {
                        ObjKind::Array(a) => a[i - 1],
                        ObjKind::Vector(v) => v.items[i - 1],
                        _ => Val::UNDEF,
                    }
                    .0;
                }
                o.dynp.as_ref().and_then(|d| d.vals.get(i - l - 1)).copied().unwrap_or(Val::UNDEF).0
            }
            None => Val::UNDEF.0,
        }
    }
    pub extern "C" fn throw_value(v: u64) -> u64 {
        vm().throw(Val(v));
        abi::EXC
    }
    pub extern "C" fn take_exception() -> u64 {
        vm().take_pending().0
    }
    pub extern "C" fn exc_matches(m: u64) -> u64 {
        let v = vm().pending.unwrap_or(Val::UNDEF);
        // resolving the type must not clobber the pending exception
        let saved = vm().pending.take();
        let r = abcrt::resolve_class(m as u32);
        vm().pending = saved;
        match r {
            Ok(c) => props::is_type(v, c) as u64,
            Err(_) => 0,
        }
    }
    pub extern "C" fn make_arguments(argc: u64, argv: u64, from: u64) -> u64 {
        let a = vals(argv, argc);
        let from = (from as usize).min(a.len());
        Val::obj(vm().new_array(a[from..].to_vec())).0
    }
    pub extern "C" fn unsupported(method: u64, pos: u64) -> u64 {
        ret(Err(throw_error(
            ErrKind::Verify,
            &format!("unsupported instruction in method {} at offset {}", method, pos),
        )))
    }
    pub extern "C" fn string_const(index: u64) -> u64 {
        unsafe { abc().string_vals.get_unchecked(index as usize).0 }
    }
}

fn index_of(v: Val) -> Option<u32> {
    if v.is_int() && v.as_i32() >= 0 {
        return Some(v.as_i32() as u32);
    }
    if v.is_double() {
        let d = v.as_f64();
        if d >= 0.0 && d < 4294967295.0 && d.fract() == 0.0 {
            return Some(d as u32);
        }
    }
    None
}

fn elem_count(o: &Obj) -> usize {
    match &o.kind {
        ObjKind::Array(a) => a.len(),
        ObjKind::Vector(v) => v.items.len(),
        _ => 0,
    }
}

/// Next enumeration index after `i` (1-based): elements first, then dynamic properties.
fn enum_next(o: &Obj, i: u32) -> Option<u32> {
    let total = elem_count(o) + o.dynp.as_ref().map(|d| d.keys.len()).unwrap_or(0);
    let n = i as usize + 1;
    (n <= total).then_some(n as u32)
}

fn super_binding(cls: u64, m: &Mn) -> conv::RF<Option<Binding>> {
    let c = abc().classes[cls as usize];
    let sup = unsafe { (*c).sup };
    if sup.is_null() {
        return Ok(None);
    }
    Ok(unsafe { (*sup).itraits.find(m.name, &m.ns).copied() })
}

/// Addresses of all imports, in `abi::Import` order.
pub fn table() -> Vec<usize> {
    // The function-pointer type check makes a wrong parameter count a compile error.
    macro_rules! word {
        ($p:ident) => {
            u64
        };
    }
    macro_rules! addrs {
        ($($name:ident ( $($p:ident),* );)*) => {
            vec![$({
                let fp: extern "C" fn($(word!($p)),*) -> u64 = f::$name;
                fp as usize
            }),*]
        };
    }
    let t: Vec<usize> = abi::for_each_import!(addrs);
    assert_eq!(t.len(), abi::imp::NAMES.len());
    t
}
