//! Vector.<T>: one specialised class per element type, created on demand.


use super::array::{self, cmp_numeric, cmp_string, cmp_with, each, join, rel_index, sort_pairs};
use super::*;
use crate::errors::{throw_error, ErrKind};
use crate::props;

static mut TEMPLATE: *mut ClassRt = std::ptr::null_mut();

fn vd(this: Val) -> RF<&'static mut VectorData> {
    match this.as_obj().map(|o| &mut o.kind) {
        Some(ObjKind::Vector(v)) => Ok(v),
        _ => Err(throw_error(ErrKind::Type, "Error #1034: Type Coercion failed: not a Vector.")),
    }
}

fn check_fixed(v: &VectorData) -> RF<()> {
    if v.fixed {
        return Err(throw_error(ErrKind::Range, "Error #1126: Cannot change the length of a fixed Vector."));
    }
    Ok(())
}

fn coerce_all(kind: u8, src: &[Val]) -> RF<Vec<Val>> {
    src.iter().map(|v| conv::coerce_kind(*v, kind)).collect()
}

/// A new, empty vector of the same class as `this`.
fn new_like(this: Val, items: Vec<Val>) -> Val {
    let o = this.as_obj().unwrap();
    let kind = vd(this).map(|v| v.kind).unwrap_or(abi::K_ANY);
    Val::obj(vm().alloc(o.class, ObjKind::Vector(VectorData { items, fixed: false, kind })))
}

fn elem_kind(elem: *mut ClassRt) -> u8 {
    let c = &vm().core;
    if elem.is_null() {
        abi::K_ANY
    } else if elem == c.int {
        abi::K_INT
    } else if elem == c.uint {
        abi::K_UINT
    } else if elem == c.number {
        abi::K_NUMBER
    } else if elem == c.boolean {
        abi::K_BOOLEAN
    } else if elem == c.string {
        abi::K_STRING
    } else {
        abi::K_OBJECT
    }
}

fn alloc_vector(c: *mut ClassRt) -> ObjKind {
    let kind = unsafe { (*c).vector_of.map(|(_, k)| k).unwrap_or(abi::K_ANY) };
    ObjKind::Vector(VectorData { items: Vec::new(), fixed: false, kind })
}

fn ctor(this: Val, a: &[Val]) -> R {
    let len = conv::to_uint32(arg(a, 0))? as usize;
    let fixed = arg_bool(a, 1, false);
    let v = vd(this)?;
    let d = conv::coerce_kind(Val::UNDEF, v.kind)?;
    let d = if v.kind == abi::K_ANY { Val::UNDEF } else if v.kind == abi::K_OBJECT { Val::NULL } else { d };
    v.items = vec![d; len];
    v.fixed = fixed;
    Ok(Val::UNDEF)
}

/// The class `Vector.<elem>` (elem null = `*`).
pub fn vector_class(elem: *mut ClassRt) -> *mut ClassRt {
    let vm_ = vm();
    if let Some(&c) = vm_.vector_classes.get(&(elem as usize)) {
        return c;
    }
    let ename = if elem.is_null() { "*".to_string() } else { unsafe { (*elem).full_name.clone() } };
    let name = format!("Vector.<{}>", ename);
    let n = vm_.intern(&name);
    let ns = vm_.ns_public_uri("__AS3__.vec");
    let tmpl = unsafe { TEMPLATE };
    let mut c = ClassRt::new(n, format!("__AS3__.vec::{}", name), ns, vm_.core.object);
    c.itraits = unsafe { (*tmpl).itraits.clone() };
    c.builtin = Builtin::Vector;
    c.alloc = Some(alloc_vector);
    c.native_ctor = Some(ctor);
    c.vector_of = Some((elem, elem_kind(elem)));
    c.call_fn = Some(|cls, a| {
        // Vector.<T>(source): convert an Array or Vector
        let c = props::class_of_value(cls);
        let src = arg(a, 0);
        let list = array::items(src)?.clone();
        let v = props::construct(c, &[])?;
        let kind = vd(v)?.kind;
        vd(v)?.items = coerce_all(kind, &list)?;
        Ok(v)
    });
    let c = Box::into_raw(Box::new(c));
    make_class_object(c);
    vm_.vector_classes.insert(elem as usize, c);
    c
}

fn sort(this: Val, a: &[Val]) -> R {
    let f = arg(a, 0);
    let mut values: Vec<(usize, Val)> = vd(this)?.items.clone().into_iter().enumerate().collect();
    let ok = if props::is_callable(f) {
        sort_pairs(&mut values, 0, |x, y| cmp_with(f, x, y))?
    } else {
        let o = conv::to_int32(f)?;
        if o & array::NUMERIC != 0 {
            sort_pairs(&mut values, o, cmp_numeric)?
        } else {
            sort_pairs(&mut values, o, |x, y| cmp_string(x, y, o & array::CASEINSENSITIVE != 0))?
        }
    };
    if ok {
        vd(this)?.items = values.into_iter().map(|(_, v)| v).collect();
    }
    Ok(this)
}

pub fn install() {
    let vm_ = vm();
    let object = vm_.core.object;
    // the generic `Vector` (only used with .<T>)
    let generic = define_class("__AS3__.vec", "Vector", object);
    unsafe {
        (*generic).builtin = Builtin::Vector;
        TEMPLATE = generic;
    }
    vm_.core.vector = generic;
    let t = generic;
    accessor(
        t,
        "length",
        |this, _| Ok(Val::uint(vd(this)?.items.len() as u32)),
        |this, a| {
            let n = conv::to_uint32(arg(a, 0))? as usize;
            let v = vd(this)?;
            check_fixed(v)?;
            let d = conv::coerce_kind(Val::UNDEF, v.kind)?;
            let d = if v.kind == abi::K_ANY { Val::UNDEF } else if v.kind == abi::K_OBJECT { Val::NULL } else { d };
            v.items.resize(n, d);
            Ok(Val::UNDEF)
        },
    );
    accessor(
        t,
        "fixed",
        |this, _| Ok(Val::bool(vd(this)?.fixed)),
        |this, a| {
            vd(this)?.fixed = arg_bool(a, 0, false);
            Ok(Val::UNDEF)
        },
    );
    method(t, "push", |this, a| {
        let v = vd(this)?;
        check_fixed(v)?;
        let add = coerce_all(v.kind, a)?;
        let v = vd(this)?;
        v.items.extend(add);
        Ok(Val::uint(v.items.len() as u32))
    });
    method(t, "pop", |this, _| {
        let v = vd(this)?;
        check_fixed(v)?;
        Ok(v.items.pop().unwrap_or(Val::UNDEF))
    });
    method(t, "shift", |this, _| {
        let v = vd(this)?;
        check_fixed(v)?;
        Ok(if v.items.is_empty() { Val::UNDEF } else { v.items.remove(0) })
    });
    method(t, "unshift", |this, a| {
        let v = vd(this)?;
        check_fixed(v)?;
        let add = coerce_all(v.kind, a)?;
        let v = vd(this)?;
        v.items.splice(0..0, add);
        Ok(Val::uint(v.items.len() as u32))
    });
    method(t, "insertAt", |this, a| {
        let v = vd(this)?;
        check_fixed(v)?;
        let i = rel_index(arg(a, 0), v.items.len(), 0.0)?;
        let x = conv::coerce_kind(arg(a, 1), vd(this)?.kind)?;
        vd(this)?.items.insert(i, x);
        Ok(Val::UNDEF)
    });
    method(t, "removeAt", |this, a| {
        let v = vd(this)?;
        check_fixed(v)?;
        let len = v.items.len();
        let i = rel_index(arg(a, 0), len, 0.0)?;
        if i >= len {
            return Err(throw_error(ErrKind::Range, &format!("Error #1125: The index {} is out of range {}.", i, len)));
        }
        Ok(vd(this)?.items.remove(i))
    });
    method(t, "splice", |this, a| {
        let len = vd(this)?.items.len();
        if a.is_empty() {
            return Ok(new_like(this, vec![]));
        }
        let start = rel_index(a[0], len, 0.0)?;
        let count = if a.len() > 1 {
            let d = conv::to_number(a[1])?;
            if d.is_nan() || d < 0.0 {
                0
            } else {
                (d as usize).min(len - start)
            }
        } else {
            len - start
        };
        let kind = vd(this)?.kind;
        let insert = if a.len() > 2 { coerce_all(kind, &a[2..])? } else { vec![] };
        let v = vd(this)?;
        if v.fixed && insert.len() != count {
            check_fixed(v)?;
        }
        let removed: Vec<Val> = v.items.splice(start..start + count, insert).collect();
        Ok(new_like(this, removed))
    });
    method(t, "slice", |this, a| {
        let l = vd(this)?.items.clone();
        let s = rel_index(arg(a, 0), l.len(), 0.0)?;
        let e = rel_index(arg(a, 1), l.len(), l.len() as f64)?;
        Ok(new_like(this, if s < e { l[s..e].to_vec() } else { vec![] }))
    });
    method(t, "concat", |this, a| {
        let mut out = vd(this)?.items.clone();
        for x in a {
            out.extend_from_slice(&vd(*x)?.items);
        }
        Ok(new_like(this, out))
    });
    method(t, "join", |this, a| {
        let sep = if arg(a, 0).is_undef() { ",".to_string() } else { arg_string(a, 0)? };
        let l = vd(this)?.items.clone();
        let s16: Vec<u16> = sep.encode_utf16().collect();
        Ok(Val::str(join(&l, &s16)?))
    });
    method(t, "toString", |this, _| {
        let l = vd(this)?.items.clone();
        Ok(Val::str(join(&l, &[b',' as u16])?))
    });
    method(t, "reverse", |this, _| {
        vd(this)?.items.reverse();
        Ok(this)
    });
    method(t, "indexOf", |this, a| {
        let l = vd(this)?.items.clone();
        let x = arg(a, 0);
        let from = rel_index(arg(a, 1), l.len(), 0.0)?;
        Ok(Val::int(l.iter().skip(from).position(|v| conv::strict_equals(*v, x)).map(|p| (p + from) as i32).unwrap_or(-1)))
    });
    method(t, "lastIndexOf", |this, a| {
        let l = vd(this)?.items.clone();
        let x = arg(a, 0);
        let from = if a.len() > 1 { conv::to_number(a[1])? } else { f64::INFINITY };
        let from = if from < 0.0 { l.len() as f64 + from } else { from };
        if from < 0.0 || l.is_empty() {
            return Ok(Val::int(-1));
        }
        let start = from.min(l.len() as f64 - 1.0) as usize;
        Ok(Val::int((0..=start).rev().find(|&i| conv::strict_equals(l[i], x)).map(|i| i as i32).unwrap_or(-1)))
    });
    method(t, "every", |this, a| {
        let mut r = true;
        each(this, a, |_, x| {
            r = conv::to_bool(x);
            Ok(r)
        })?;
        Ok(Val::bool(r))
    });
    method(t, "some", |this, a| {
        let mut r = false;
        each(this, a, |_, x| {
            r = conv::to_bool(x);
            Ok(!r)
        })?;
        Ok(Val::bool(r))
    });
    method(t, "forEach", |this, a| {
        each(this, a, |_, _| Ok(true))?;
        Ok(Val::UNDEF)
    });
    method(t, "map", |this, a| {
        let mut out = vec![];
        each(this, a, |_, x| {
            out.push(x);
            Ok(true)
        })?;
        let kind = vd(this)?.kind;
        let out = coerce_all(kind, &out)?;
        Ok(new_like(this, out))
    });
    method(t, "filter", |this, a| {
        let mut out = vec![];
        each(this, a, |item, x| {
            if conv::to_bool(x) {
                out.push(item);
            }
            Ok(true)
        })?;
        Ok(new_like(this, out))
    });
    method(t, "sort", sort);

    let c = &vm_.core;
    let (int, uint, number) = (c.int, c.uint, c.number);
    vm_.core.vector_int = vector_class(int);
    vm_.core.vector_uint = vector_class(uint);
    vm_.core.vector_number = vector_class(number);
    vm_.core.vector_object = vector_class(std::ptr::null_mut());
}
