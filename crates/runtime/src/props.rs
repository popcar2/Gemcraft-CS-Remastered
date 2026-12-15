//! Property access, calls, construction and scope lookup.

use crate::conv::{self, RF};
use crate::errors::{throw_error, ErrKind};
use crate::gc::{Str, Val, V};
use crate::object::*;
use crate::vm::{vm, FindCache, PropCache};

// ------------------------------------------------------------------ helpers

/// Class whose traits apply to a primitive.
pub fn prim_class(v: Val) -> *mut ClassRt {
    let c = &vm().core;
    match v.view() {
        V::Str(_) => c.string,
        V::Int(_) => c.int,
        V::Num(_) => c.number,
        V::Bool(_) => c.boolean,
        _ => std::ptr::null_mut(),
    }
}

/// (traits, cache key, holder object) for a value
#[inline]
fn traits_of(v: Val) -> Option<(&'static Traits, usize, *mut Obj)> {
    if let Some(o) = v.as_obj() {
        let p = o as *mut Obj;
        if let ObjKind::Class(c) = o.kind {
            return Some((unsafe { &(*c).ctraits }, c as usize | 1, p));
        }
        if o.class.is_null() {
            return None;
        }
        return Some((&o.class().itraits, o.class as usize, p));
    }
    let c = prim_class(v);
    if c.is_null() {
        None
    } else {
        Some((unsafe { &(*c).itraits }, c as usize, std::ptr::null_mut()))
    }
}

fn resolve(v: Val, name: *mut Str, ns: &NsSpec, cache: Option<&mut PropCache>) -> Option<(Binding, *mut Obj)> {
    let (t, key, holder) = traits_of(v)?;
    if let Some(c) = &cache {
        if c.key == key {
            return c.binding.map(|b| (b, holder));
        }
    }
    let mut b = t.find(name, ns).copied();
    let own = b.is_some();
    if !own {
        if let Some(o) = v.as_obj() {
            if matches!(o.kind, ObjKind::Class(_)) {
                // class objects also have Class/Object instance members
                let cc = vm().core.class;
                b = unsafe { (*cc).itraits.find(name, ns).copied() };
            }
        }
    }
    if let Some(c) = cache {
        c.fill(v, key, holder, b, own);
    }
    b.map(|b| (b, holder))
}

/// GCCS_PROFILE_NATIVES=1: time spent in each native method (inclusive),
/// printed when the run ends.
pub mod profile {
    use std::sync::atomic::{AtomicU8, Ordering};
    static ON: AtomicU8 = AtomicU8::new(2);
    thread_local! {
        static T: std::cell::RefCell<rustc_hash::FxHashMap<&'static str, (f64, u64)>> = Default::default();
    }
    #[inline]
    pub fn on() -> bool {
        match ON.load(Ordering::Relaxed) {
            2 => {
                let v = std::env::var_os("GCCS_PROFILE_NATIVES").is_some();
                ON.store(v as u8, Ordering::Relaxed);
                v
            }
            v => v == 1,
        }
    }
    pub fn add(name: &'static str, t0: u64) {
        let dt = crate::clock::ticks().wrapping_sub(t0);
        T.with(|t| {
            let mut t = t.borrow_mut();
            let e = t.entry(name).or_default();
            e.0 += crate::clock::ticks_to_ms(dt);
            e.1 += 1;
        });
    }
    pub fn reset() {
        T.with(|t| t.borrow_mut().clear());
    }
    pub fn report() {
        if !on() {
            return;
        }
        T.with(|t| {
            let mut v: Vec<_> = t.borrow().iter().map(|(k, v)| (*k, *v)).collect();
            v.sort_by(|a, b| b.1 .0.total_cmp(&a.1 .0));
            for (name, (ms, n)) in v.into_iter().take(25) {
                eprintln!("  {name:40} {ms:9.1} ms {n:9} calls");
            }
        });
    }
}

pub fn call_method(m: &MethodRef, this: Val, args: &[Val]) -> RF<Val> {
    match m.f {
        Func::Compiled(f, _) => {
            let r = unsafe { f(m.scope as u64, this.0, args.len() as u64, args.as_ptr() as *const u64) };
            if r == abi::EXC {
                Err(Thrown)
            } else {
                Ok(Val(r))
            }
        }
        Func::Native(f, name) => {
            crate::errors::set_native(name);
            if profile::on() {
                let t0 = crate::clock::ticks();
                let r = f(this, args);
                profile::add(name, t0);
                return r;
            }
            f(this, args)
        }
        Func::Abstract(i) => Err(throw_error(ErrKind::Type, &format!("Error #1001: method {} is abstract", i))),
    }
}

pub fn read_binding(v: Val, holder: *mut Obj, b: &Binding) -> RF<Val> {
    match b {
        Binding::Slot { idx, .. } => Ok(unsafe { (*holder).slots[*idx as usize] }),
        Binding::Method(m) => Ok(Val::obj(make_closure(*m, Some(v)))),
        Binding::Accessor { get: Some(g), .. } => call_method(g, v, &[]),
        Binding::Accessor { get: None, .. } => {
            Err(throw_error(ErrKind::Reference, "Error #1077: Illegal read of write-only property"))
        }
    }
}

pub fn write_binding(v: Val, holder: *mut Obj, b: &Binding, x: Val, init: bool) -> RF<()> {
    match b {
        Binding::Slot { idx, kind, cnst } => {
            if *cnst && !init {
                return Err(throw_error(ErrKind::Reference, "Error #1074: Illegal write to read-only property"));
            }
            let x = conv::coerce_kind(x, *kind)?;
            unsafe { (*holder).slots[*idx as usize] = x };
            Ok(())
        }
        Binding::Accessor { set: Some(s), .. } => call_method(s, v, &[x]).map(|_| ()),
        Binding::Accessor { set: None, .. } => {
            Err(throw_error(ErrKind::Reference, "Error #1074: Illegal write to read-only property"))
        }
        Binding::Method(_) => Err(throw_error(ErrKind::Reference, "Error #1037: Cannot assign to a method")),
    }
}

pub fn make_closure(m: MethodRef, this: Option<Val>) -> *mut Obj {
    let vm_ = vm();
    vm_.alloc(vm_.core.function, ObjKind::Function(FuncObj { method: m, bound_this: this }))
}

pub fn native_function(name: &'static str, f: NativeFn) -> Val {
    Val::obj(make_closure(MethodRef { f: Func::Native(f, name), scope: std::ptr::null_mut() }, None))
}

pub fn is_callable(v: Val) -> bool {
    matches!(v.as_obj().map(|o| &o.kind), Some(ObjKind::Function(_)) | Some(ObjKind::Class(_)))
}

fn null_error(v: Val, name: *mut Str) -> Thrown {
    let n = if name.is_null() { "?".into() } else { unsafe { (*name).to_string_lossy() } };
    if v.is_undef() {
        throw_error(ErrKind::Type, &format!("Error #1010: A term is undefined and has no properties ({})", n))
    } else {
        throw_error(
            ErrKind::Type,
            &format!("Error #1009: Cannot access a property or method of a null object reference ({})", n),
        )
    }
}

/// parse an array index from a property name
pub fn str_index(s: &Str) -> Option<u32> {
    let c = &s.chars;
    if c.is_empty() || c.len() > 10 || (c.len() > 1 && c[0] == b'0' as u16) {
        return None;
    }
    let mut v: u64 = 0;
    for &x in c.iter() {
        if !(b'0' as u16..=b'9' as u16).contains(&x) {
            return None;
        }
        v = v * 10 + (x - b'0' as u16) as u64;
    }
    if v < u32::MAX as u64 {
        Some(v as u32)
    } else {
        None
    }
}

fn has_native_base(c: *mut ClassRt) -> bool {
    let mut c = c;
    while !c.is_null() {
        unsafe {
            if (*c).abc_index.is_none() && (*c).builtin == Builtin::None {
                return true;
            }
            c = (*c).sup;
        }
    }
    false
}

fn is_dynamic_holder(o: &Obj) -> bool {
    match o.kind {
        ObjKind::Activation | ObjKind::Global(_) | ObjKind::Class(_) | ObjKind::Scope { .. } => true,
        _ => o.class.is_null() || !o.class().sealed,
    }
}

// ------------------------------------------------------------------ indexed access

pub fn get_index(o: &mut Obj, i: u32) -> RF<Option<Val>> {
    match &o.kind {
        ObjKind::Array(a) => Ok(Some(a.get(i as usize).copied().unwrap_or(Val::UNDEF))),
        ObjKind::Vector(v) => match v.items.get(i as usize) {
            Some(x) => Ok(Some(*x)),
            None => Err(throw_error(
                ErrKind::Range,
                &format!("Error #1125: The index {} is out of range {}.", i, v.items.len()),
            )),
        },
        ObjKind::ByteArray(b) => Ok(Some(b.data.get(i as usize).map(|&x| Val::int(x as i32)).unwrap_or(Val::UNDEF))),
        _ => Ok(None),
    }
}

pub fn set_index(o: &mut Obj, i: u32, v: Val) -> RF<bool> {
    match &mut o.kind {
        ObjKind::Array(a) => {
            let i = i as usize;
            if i >= a.len() {
                if i > 100_000_000 {
                    return Err(throw_error(ErrKind::Range, "Array index too large"));
                }
                a.resize(i + 1, Val::UNDEF);
            }
            a[i] = v;
            Ok(true)
        }
        ObjKind::Vector(vd) => {
            let i = i as usize;
            let len = vd.items.len();
            if i > len || (vd.fixed && i == len) {
                return Err(throw_error(
                    ErrKind::Range,
                    &format!("Error #1125: The index {} is out of range {}.", i, len),
                ));
            }
            let kind = vd.kind;
            let x = conv::coerce_kind(v, kind)?;
            if let ObjKind::Vector(vd) = &mut o.kind {
                if i == vd.items.len() {
                    vd.items.push(x);
                } else {
                    vd.items[i] = x;
                }
            }
            Ok(true)
        }
        ObjKind::ByteArray(b) => {
            let x = conv::to_int32(v)? as u8;
            let i = i as usize;
            if i >= b.data.len() {
                b.data.resize(i + 1, 0);
            }
            b.data[i] = x;
            Ok(true)
        }
        _ => Ok(false),
    }
}

#[inline]
fn num_index(v: Val) -> Option<u32> {
    if v.is_int() {
        let i = v.as_i32();
        return if i >= 0 { Some(i as u32) } else { None };
    }
    if v.is_double() {
        let d = v.as_f64();
        if d >= 0.0 && d < 4294967295.0 && d.fract() == 0.0 {
            return Some(d as u32);
        }
    }
    None
}

// ------------------------------------------------------------------ get / set

pub fn get_named(v: Val, name: *mut Str, ns: &NsSpec, cache: Option<&mut PropCache>) -> RF<Val> {
    if v.is_nullish() {
        return Err(null_error(v, name));
    }
    if let Some((b, holder)) = resolve(v, name, ns, cache) {
        return read_binding(v, holder, &b);
    }
    if let Some(o) = v.as_obj() {
        if let Some(i) = str_index(unsafe { &*name }) {
            if let Some(x) = get_index(o, i)? {
                return Ok(x);
            }
        }
        if ns.has_public() {
            if let Some(x) = o.get_dyn(name) {
                return Ok(x);
            }
        }
        if !o.class.is_null() && o.class().sealed && !is_dynamic_holder(o) && has_native_base(o.class) {
            vm().note_missing(format!("get {}.{}", o.class().full_name, unsafe { (*name).to_string_lossy() }));
        }
        return Ok(Val::UNDEF);
    }
    Ok(Val::UNDEF)
}

pub fn get_public(v: Val, name: *mut Str) -> RF<Val> {
    get_named(v, name, &NsSpec::One(NS_PUBLIC), None)
}

pub fn get_rt(v: Val, ns: &NsSpec, name: Val) -> RF<Val> {
    if let Some(o) = v.as_obj() {
        if let Some(i) = num_index(name) {
            if let Some(x) = get_index(o, i)? {
                return Ok(x);
            }
        }
    }
    if v.is_nullish() {
        return Err(null_error(v, std::ptr::null_mut()));
    }
    let s = conv::to_str(name)?;
    let s = vm().intern_ptr(s);
    get_named(v, s, ns, None)
}

pub fn set_named(v: Val, name: *mut Str, ns: &NsSpec, x: Val, cache: Option<&mut PropCache>, init: bool) -> RF<()> {
    if v.is_nullish() {
        return Err(null_error(v, name));
    }
    let mut cache = cache;
    if let Some((b, holder)) = resolve(v, name, ns, cache.as_deref_mut()) {
        // the class's own initialisation may write its constants
        if let (true, Some(c)) = (init, cache) {
            unsafe { (*c.fast).set = (*c.fast).get };
        }
        return write_binding(v, holder, &b, x, init);
    }
    let o = match v.as_obj() {
        Some(o) => o,
        None => return Ok(()),
    };
    if let Some(i) = str_index(unsafe { &*name }) {
        if set_index(o, i, x)? {
            return Ok(());
        }
    }
    if !is_dynamic_holder(o) {
        if has_native_base(o.class) {
            vm().note_missing(format!("set {}.{}", o.class().full_name, unsafe { (*name).to_string_lossy() }));
            return Ok(());
        }
        return Err(throw_error(
            ErrKind::Reference,
            &format!(
                "Error #1056: Cannot create property {} on {}.",
                unsafe { (*name).to_string_lossy() },
                o.class().full_name
            ),
        ));
    }
    o.set_dyn(name, x);
    Ok(())
}

pub fn set_public(v: Val, name: *mut Str, x: Val) -> RF<()> {
    set_named(v, name, &NsSpec::One(NS_PUBLIC), x, None, false)
}

pub fn set_rt(v: Val, ns: &NsSpec, name: Val, x: Val, init: bool) -> RF<()> {
    if let Some(o) = v.as_obj() {
        if let Some(i) = num_index(name) {
            if set_index(o, i, x)? {
                return Ok(());
            }
        }
    }
    if v.is_nullish() {
        return Err(null_error(v, std::ptr::null_mut()));
    }
    let s = conv::to_str(name)?;
    let s = vm().intern_ptr(s);
    set_named(v, s, ns, x, None, init)
}

pub fn delete_named(v: Val, name: *mut Str) -> RF<bool> {
    let o = match v.as_obj() {
        Some(o) => o,
        None => return Ok(false),
    };
    if let Some(i) = str_index(unsafe { &*name }) {
        match &mut o.kind {
            ObjKind::Array(a) => {
                if (i as usize) < a.len() {
                    a[i as usize] = Val::UNDEF;
                }
                return Ok(true);
            }
            _ => {}
        }
    }
    Ok(o.dynp.as_mut().map(|d| d.delete(name)).unwrap_or(false))
}

pub fn has_property(v: Val, name: *mut Str) -> bool {
    if let Some((t, _, _)) = traits_of(v) {
        if t.find_ns(name, NS_PUBLIC).is_some() {
            return true;
        }
    }
    if let Some(o) = v.as_obj() {
        if let Some(i) = str_index(unsafe { &*name }) {
            match &o.kind {
                ObjKind::Array(a) => return (i as usize) < a.len(),
                ObjKind::Vector(vd) => return (i as usize) < vd.items.len(),
                _ => {}
            }
        }
        return o.get_dyn(name).is_some();
    }
    false
}

// ------------------------------------------------------------------ calls

pub fn call_named(v: Val, name: *mut Str, ns: &NsSpec, args: &[Val], cache: Option<&mut PropCache>) -> RF<Val> {
    if v.is_nullish() {
        return Err(null_error(v, name));
    }
    if let Some((b, holder)) = resolve(v, name, ns, cache) {
        if let Binding::Method(m) = &b {
            return call_method(m, v, args);
        }
        let f = read_binding(v, holder, &b)?;
        return call_value(f, v, args);
    }
    let f = get_named(v, name, ns, None)?;
    if !is_callable(f) {
        let cls = traits_of(v).map(|_| ()).and(v.as_obj().map(|o| o.class().full_name.clone()));
        let what = format!(
            "{}.{}",
            cls.unwrap_or_else(|| conv::type_of(v).to_string()),
            unsafe { (*name).to_string_lossy() }
        );
        if v.as_obj().map(|o| has_native_base(o.class)).unwrap_or(false) {
            vm().note_missing(format!("call {}", what));
        }
        return Err(throw_error(ErrKind::Type, &format!("Error #1006: {} is not a function.", what)));
    }
    call_value(f, v, args)
}

pub fn call_public(v: Val, name: &str, args: &[Val]) -> RF<Val> {
    let n = vm().intern(name);
    call_named(v, n, &NsSpec::One(NS_PUBLIC), args, None)
}

pub fn call_value(f: Val, this: Val, args: &[Val]) -> RF<Val> {
    if let Some(o) = f.as_obj() {
        match &o.kind {
            ObjKind::Function(fo) => {
                let this = fo.bound_this.unwrap_or(this);
                let m = fo.method;
                return call_method(&m, this, args);
            }
            ObjKind::Class(c) => {
                let c = *c;
                let mut k = c;
                while !k.is_null() {
                    if let Some(cf) = unsafe { (*k).call_fn } {
                        return cf(f, args);
                    }
                    k = unsafe { (*k).sup };
                }
                if args.len() != 1 {
                    return Err(throw_error(ErrKind::Argument, "Error #1112: Argument count mismatch on class coercion"));
                }
                return coerce_to_class(args[0], c);
            }
            _ => {}
        }
    }
    Err(throw_error(ErrKind::Type, &format!("Error #1006: value is not a function ({}).", conv::debug_string(f))))
}

// ------------------------------------------------------------------ construction

pub fn construct_super(this: Val, base: *mut ClassRt, args: &[Val]) -> RF<()> {
    let mut c = base;
    while !c.is_null() {
        unsafe {
            if let Some(m) = &(*c).iinit {
                call_method(m, this, args)?;
                return Ok(());
            }
            if let Some(n) = (*c).native_ctor {
                n(this, args)?;
                return Ok(());
            }
            c = (*c).sup;
        }
    }
    Ok(())
}

pub fn construct(c: *mut ClassRt, args: &[Val]) -> RF<Val> {
    let cr = unsafe { &*c };
    if cr.is_interface {
        return Err(throw_error(ErrKind::Type, &format!("Error #1001: {} cannot be instantiated", cr.full_name)));
    }
    let kind = match cr.alloc {
        Some(a) => a(c),
        None => ObjKind::Plain,
    };
    let o = vm().alloc(c, kind);
    let v = Val::obj(o);
    construct_super(v, c, args)?;
    Ok(v)
}

pub fn construct_value(ctor: Val, args: &[Val]) -> RF<Val> {
    if let Some(o) = ctor.as_obj() {
        match &o.kind {
            ObjKind::Class(c) => return construct(*c, args),
            ObjKind::Function(_) => {
                let obj = Val::obj(vm().new_object());
                let r = call_value(ctor, obj, args)?;
                return Ok(if r.is_obj() { r } else { obj });
            }
            _ => {}
        }
    }
    Err(throw_error(
        ErrKind::Type,
        &format!("Error #1007: Instantiation attempted on a non-constructor ({}).", conv::debug_string(ctor)),
    ))
}

// ------------------------------------------------------------------ types

pub fn class_of_value(v: Val) -> *mut ClassRt {
    match v.as_obj() {
        Some(o) => match o.kind {
            ObjKind::Class(c) => c,
            _ => std::ptr::null_mut(),
        },
        None => std::ptr::null_mut(),
    }
}

pub fn is_type(v: Val, c: *mut ClassRt) -> bool {
    if c.is_null() {
        return true;
    }
    let core = &vm().core;
    if c == core.object {
        return !v.is_nullish();
    }
    match v.view() {
        V::Undef | V::Null => false,
        V::Int(i) => c == core.int || c == core.number || (c == core.uint && i >= 0),
        V::Num(d) => {
            c == core.number
                || (c == core.int && d == (conv::f64_to_i32(d) as f64) && !(d == 0.0 && d.is_sign_negative()))
                || (c == core.uint && d >= 0.0 && d <= 4294967295.0 && d.fract() == 0.0)
        }
        V::Str(_) => c == core.string,
        V::Bool(_) => c == core.boolean,
        V::Obj(o) => match o.kind {
            ObjKind::Class(_) => c == core.class,
            ObjKind::Function(_) => c == core.function,
            _ => !o.class.is_null() && o.class().is_subclass_of(c),
        },
    }
}

pub fn coerce_to_class(v: Val, c: *mut ClassRt) -> RF<Val> {
    let core = &vm().core;
    if c.is_null() {
        return Ok(v);
    }
    if c == core.int {
        return Ok(Val::int(conv::to_int32(v)?));
    }
    if c == core.uint {
        return Ok(Val::uint(conv::to_uint32(v)?));
    }
    if c == core.number {
        return Ok(Val::num(conv::to_number(v)?));
    }
    if c == core.boolean {
        return Ok(Val::bool(conv::to_bool(v)));
    }
    if c == core.string {
        return conv::coerce_str(v);
    }
    if v.is_nullish() {
        return Ok(Val::NULL);
    }
    if c == core.object || is_type(v, c) {
        return Ok(v);
    }
    Err(throw_error(
        ErrKind::Type,
        &format!(
            "Error #1034: Type Coercion failed: cannot convert {} to {}.",
            conv::debug_string(v),
            unsafe { &(*c).full_name }
        ),
    ))
}

// ------------------------------------------------------------------ scopes

fn scope_has(v: Val, name: *mut Str, ns: &NsSpec, with: bool) -> bool {
    if let Some((t, _, _)) = traits_of(v) {
        if t.find(name, ns).is_some() {
            return true;
        }
    }
    if let Some(o) = v.as_obj() {
        if (with || matches!(o.kind, ObjKind::Global(_) | ObjKind::Activation)) && o.get_dyn(name).is_some() {
            return true;
        }
    }
    false
}

fn cache_key(v: Val) -> usize {
    v.as_obj().map(|o| o.class as usize).unwrap_or(0)
}

pub fn find_property(
    scopes: &[Val],
    env: *mut Obj,
    name: *mut Str,
    ns: &NsSpec,
    strict: bool,
    cache: Option<&mut FindCache>,
) -> RF<Val> {
    if let Some(c) = &cache {
        match c.kind {
            1 if (c.depth as usize) < scopes.len() && cache_key(scopes[c.depth as usize]) == c.key => {
                return Ok(scopes[c.depth as usize]);
            }
            2 => return Ok(c.val),
            _ => {}
        }
    }
    for (i, &s) in scopes.iter().enumerate().rev() {
        if scope_has(s, name, ns, false) {
            if let Some(c) = cache {
                if s.is_obj() {
                    *c = FindCache { fixed: abi::EXC, kind: 1, depth: i as u32, key: cache_key(s), val: Val::UNDEF };
                }
            }
            return Ok(s);
        }
    }
    let mut fixed = true;
    let mut e = env;
    while !e.is_null() {
        let (val, parent, with) = match unsafe { &(*e).kind } {
            ObjKind::Scope { val, parent, with } => (*val, *parent, *with),
            _ => break,
        };
        if scope_has(val, name, ns, with) {
            if let Some(c) = cache {
                if fixed && val.as_obj().is_some_and(|o| matches!(o.kind, ObjKind::Class(_))) {
                    *c = FindCache { fixed: val.0, kind: 2, depth: 0, key: 0, val };
                }
            }
            return Ok(val);
        }
        // scopes within a class (functions' variables, `with`) may be
        // others the next time
        fixed &= !with && val.as_obj().is_some_and(|o| matches!(o.kind, ObjKind::Class(_)));
        e = parent;
    }
    // global definitions
    if let Some(owner) = crate::abcrt::find_script_owner(name, ns)? {
        if let Some(c) = cache {
            *c = FindCache { fixed: owner.0, kind: 2, depth: 0, key: 0, val: owner };
        }
        return Ok(owner);
    }
    let g = Val::obj(vm().native_global);
    if scope_has(g, name, ns, false) || crate::builtins::stub::try_stub(name, ns) {
        if let Some(c) = cache {
            *c = FindCache { fixed: g.0, kind: 2, depth: 0, key: 0, val: g };
        }
        return Ok(g);
    }
    if strict {
        return Err(throw_error(
            ErrKind::Reference,
            &format!("Error #1065: Variable {} is not defined.", unsafe { (*name).to_string_lossy() }),
        ));
    }
    // non-strict: the global object
    Ok(global_scope(scopes, env))
}

pub fn global_scope(scopes: &[Val], env: *mut Obj) -> Val {
    let mut e = env;
    let mut last = Val::UNDEF;
    while !e.is_null() {
        match unsafe { &(*e).kind } {
            ObjKind::Scope { val, parent, .. } => {
                last = *val;
                e = *parent;
            }
            _ => break,
        }
    }
    if !last.is_undef() {
        return last;
    }
    scopes.first().copied().unwrap_or(Val::obj(vm().native_global))
}

pub fn outer_scope(env: *mut Obj, index: u32) -> Val {
    let mut chain = vec![];
    let mut e = env;
    while !e.is_null() {
        match unsafe { &(*e).kind } {
            ObjKind::Scope { val, parent, .. } => {
                chain.push(*val);
                e = *parent;
            }
            _ => break,
        }
    }
    chain.reverse();
    chain.get(index as usize).copied().unwrap_or(Val::UNDEF)
}

/// Value of a global definition (native or script), running script init if needed.
pub fn get_global(name: *mut Str, ns: &NsSpec) -> RF<Option<Val>> {
    let g = Val::obj(vm().native_global);
    if scope_has(g, name, ns, false) {
        return get_named(g, name, ns, None).map(Some);
    }
    if let Some(owner) = crate::abcrt::find_script_owner(name, ns)? {
        return get_named(owner, name, ns, None).map(Some);
    }
    Ok(None)
}

pub fn get_lex(scopes: &[Val], env: *mut Obj, mn: &Mn, cache: &mut FindCache) -> RF<Val> {
    if cache.kind == 3 {
        return Ok(cache.val);
    }
    let owner = find_property(scopes, env, mn.name, &mn.ns, true, Some(cache))?;
    // where it is is known, not yet what it is
    cache.fixed = abi::EXC;
    if owner.as_obj().map(|o| o as *mut Obj) == Some(vm().native_global) {
        let v = get_global(mn.name, &mn.ns)?.unwrap_or(Val::UNDEF);
        *cache = FindCache { fixed: v.0, kind: 3, depth: 0, key: 0, val: v };
        return Ok(v);
    }
    let v = get_named(owner, mn.name, &mn.ns, None)?;
    // classes and constants on script globals never change once defined
    if cache.kind == 2 && !v.is_nullish() {
        if let Some((t, _, _)) = traits_of(owner) {
            if let Some(Binding::Slot { cnst: true, .. }) = t.find(mn.name, &mn.ns).copied() {
                *cache = FindCache { fixed: v.0, kind: 3, depth: 0, key: 0, val: v };
                if let Some(ObjKind::Class(c)) = v.as_obj().map(|o| &o.kind) {
                    if let Some(ci) = unsafe { (**c).abc_index } {
                        vm().class_info[ci as usize].lex = v.0;
                    }
                }
            }
        }
    }
    Ok(v)
}

