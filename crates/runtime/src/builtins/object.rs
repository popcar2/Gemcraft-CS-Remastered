//! Object, Class, Function and the global functions.

use super::*;
use crate::conv::str_to_number;
use crate::errors::{throw_error, ErrKind};
use crate::props;

fn key_of(v: Val) -> RF<*mut Str> {
    let s = conv::to_str(v)?;
    Ok(vm().intern_ptr(s))
}

pub fn class_name_of(v: Val) -> String {
    match v.view() {
        crate::gc::V::Obj(o) => match o.kind {
            ObjKind::Class(c) => unsafe { (*c).full_name.clone() },
            _ => o.class().full_name.clone(),
        },
        crate::gc::V::Int(_) => "int".into(),
        crate::gc::V::Num(d) => {
            if d.fract() == 0.0 && d.abs() < 2147483648.0 {
                "int".into()
            } else {
                "Number".into()
            }
        }
        crate::gc::V::Str(_) => "String".into(),
        crate::gc::V::Bool(_) => "Boolean".into(),
        crate::gc::V::Null => "null".into(),
        crate::gc::V::Undef => "void".into(),
    }
}

fn short_name(full: &str) -> &str {
    full.rsplit("::").next().unwrap_or(full)
}

fn object_to_string(this: Val, _: &[Val]) -> R {
    let s = match this.as_obj().map(|o| &o.kind) {
        Some(ObjKind::Class(c)) => format!("[class {}]", short_name(unsafe { &(*(*c)).full_name })),
        _ => format!("[object {}]", short_name(&class_name_of(this))),
    };
    ok_str(&s)
}

fn function_call(this: Val, args: &[Val]) -> R {
    let t = arg(args, 0);
    let rest = if args.len() > 1 { &args[1..] } else { &[] };
    props::call_value(this, t, rest)
}

fn function_apply(this: Val, args: &[Val]) -> R {
    let t = arg(args, 0);
    let list = arg(args, 1);
    let items: Vec<Val> = match list.as_obj().map(|o| &o.kind) {
        Some(ObjKind::Array(a)) => a.clone(),
        Some(ObjKind::Vector(v)) => v.items.clone(),
        _ if list.is_nullish() => vec![],
        _ => return Err(throw_error(ErrKind::Type, "Error #1116: second argument to Function.prototype.apply must be an array.")),
    };
    props::call_value(this, t, &items)
}

fn trace(_: Val, args: &[Val]) -> R {
    let mut parts = Vec::with_capacity(args.len());
    for a in args {
        parts.push(conv::to_rust_string(*a)?);
    }
    crate::log::trace(&parts.join(" "));
    Ok(Val::UNDEF)
}

fn parse_int(_: Val, args: &[Val]) -> R {
    let s = arg_str(args, 0)?;
    let radix = arg_int(args, 1, 0)?;
    let c: Vec<u16> = s.chars.iter().copied().collect();
    let mut i = 0;
    while i < c.len() && (c[i] == 32 || (9..=13).contains(&c[i]) || c[i] == 0xA0) {
        i += 1;
    }
    let mut neg = false;
    if i < c.len() && (c[i] == b'-' as u16 || c[i] == b'+' as u16) {
        neg = c[i] == b'-' as u16;
        i += 1;
    }
    let mut r = radix as u32;
    if r == 0 || r == 16 {
        if i + 1 < c.len() && c[i] == b'0' as u16 && (c[i + 1] == b'x' as u16 || c[i + 1] == b'X' as u16) {
            i += 2;
            r = 16;
        }
    }
    if r == 0 {
        r = 10;
    }
    if !(2..=36).contains(&r) {
        return Ok(Val::NAN);
    }
    let mut v = 0.0f64;
    let mut any = false;
    while i < c.len() {
        let d = match char::from_u32(c[i] as u32).and_then(|ch| ch.to_digit(r)) {
            Some(d) => d,
            None => break,
        };
        v = v * r as f64 + d as f64;
        any = true;
        i += 1;
    }
    if !any {
        return Ok(Val::NAN);
    }
    Ok(Val::num(if neg { -v } else { v }))
}

fn parse_float(_: Val, args: &[Val]) -> R {
    let s = arg_string(args, 0)?;
    let t = s.trim_start();
    // longest prefix that is a valid number
    let b = t.as_bytes();
    let mut end = 0;
    let mut i = 0;
    if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
        i += 1;
    }
    if t[i..].starts_with("Infinity") {
        let v = if b.first() == Some(&b'-') { f64::NEG_INFINITY } else { f64::INFINITY };
        return Ok(Val::num(v));
    }
    let mut digits = false;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
        digits = true;
        end = i;
    }
    if i < b.len() && b[i] == b'.' {
        i += 1;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
            digits = true;
            end = i;
        }
    }
    if digits && i < b.len() && (b[i] == b'e' || b[i] == b'E') {
        let mut j = i + 1;
        if j < b.len() && (b[j] == b'+' || b[j] == b'-') {
            j += 1;
        }
        let st = j;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        if j > st {
            end = j;
        }
    }
    if !digits {
        return Ok(Val::NAN);
    }
    let c: Vec<u16> = t[..end].encode_utf16().collect();
    Ok(Val::num(str_to_number(&c)))
}

const URI_RESERVED: &str = ";/?:@&=+$,#";
const URI_UNESCAPED: &str = "-_.!~*'()";

fn encode(s: &Str, keep: &str) -> String {
    let text = s.to_string_lossy();
    let mut out = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || keep.contains(ch) {
            out.push(ch);
        } else {
            let mut buf = [0u8; 4];
            for b in ch.encode_utf8(&mut buf).bytes() {
                out.push_str(&format!("%{:02X}", b));
            }
        }
    }
    out
}

fn decode(s: &Str) -> String {
    let text = s.to_string_lossy();
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&text[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn escape(_: Val, args: &[Val]) -> R {
    let s = arg_str(args, 0)?;
    let mut out = String::new();
    for &c in s.chars.iter() {
        let ch = char::from_u32(c as u32).unwrap_or('?');
        if c < 128 && (ch.is_ascii_alphanumeric() || "@-_.*+/".contains(ch)) {
            out.push(ch);
        } else if c < 256 {
            out.push_str(&format!("%{:02X}", c));
        } else {
            out.push_str(&format!("%u{:04X}", c));
        }
    }
    ok_str(&out)
}

fn unescape(_: Val, args: &[Val]) -> R {
    let s = arg_str(args, 0)?;
    let c = &s.chars;
    let mut out = Vec::with_capacity(c.len());
    let hex = |sl: &[u16]| -> Option<u16> {
        let st: String = sl.iter().map(|&x| char::from_u32(x as u32).unwrap_or('?')).collect();
        u16::from_str_radix(&st, 16).ok()
    };
    let mut i = 0;
    while i < c.len() {
        if c[i] == b'%' as u16 {
            if i + 5 < c.len() && c[i + 1] == b'u' as u16 {
                if let Some(v) = hex(&c[i + 2..i + 6]) {
                    out.push(v);
                    i += 6;
                    continue;
                }
            }
            if i + 2 < c.len() {
                if let Some(v) = hex(&c[i + 1..i + 3]) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(c[i]);
        i += 1;
    }
    ok_str16(out)
}

pub fn install() {
    let vm_ = vm();
    let object = vm_.core.object;
    unsafe { (*object).call_fn = Some(|_, a| Ok(if arg(a, 0).is_nullish() { Val::obj(vm().new_object()) } else { a[0] })) };
    method(object, "hasOwnProperty", |this, a| {
        let k = key_of(arg(a, 0))?;
        Ok(Val::bool(props::has_property(this, k)))
    });
    method(object, "propertyIsEnumerable", |this, a| {
        let k = key_of(arg(a, 0))?;
        let r = match this.as_obj() {
            Some(o) => {
                o.get_dyn(k).is_some()
                    || props::str_index(unsafe { &*k })
                        .map(|i| match &o.kind {
                            ObjKind::Array(v) => (i as usize) < v.len(),
                            ObjKind::Vector(v) => (i as usize) < v.items.len(),
                            _ => false,
                        })
                        .unwrap_or(false)
            }
            None => false,
        };
        Ok(Val::bool(r))
    });
    method(object, "setPropertyIsEnumerable", |_, _| Ok(Val::UNDEF));
    method(object, "isPrototypeOf", |_, _| Ok(Val::FALSE));
    method(object, "toString", object_to_string);
    method(object, "toLocaleString", object_to_string);
    method(object, "valueOf", |this, _| Ok(this));
    getter(object, "constructor", |this, _| {
        let c = match this.as_obj() {
            Some(o) => match o.kind {
                ObjKind::Class(_) => vm().core.class,
                _ => o.class,
            },
            None => props::prim_class(this),
        };
        Ok(if c.is_null() { Val::NULL } else { Val::obj(unsafe { (*c).class_obj }) })
    });

    // Class was created before Object's members existed: give it a copy now.
    let class = vm_.core.class;
    unsafe { (*class).itraits = (*object).itraits.clone() };
    getter(class, "prototype", |_, _| Ok(Val::NULL));

    let function = define_class("", "Function", object);
    unsafe {
        (*function).builtin = Builtin::Function;
        (*function).sealed = false;
    }
    method(function, "call", function_call);
    method(function, "apply", function_apply);
    getter(function, "length", |_, _| Ok(Val::int(0)));
    getter(function, "prototype", |_, _| Ok(Val::NULL));
    method(function, "toString", |_, _| ok_str("function Function() {}"));
    vm_.core.function = function;

    // global functions and constants
    global_function("", "trace", trace);
    global_function("", "parseInt", parse_int);
    global_function("", "parseFloat", parse_float);
    global_function("", "isNaN", |_, a| Ok(Val::bool(arg_num(a, 0, f64::NAN)?.is_nan())));
    global_function("", "isFinite", |_, a| Ok(Val::bool(arg_num(a, 0, f64::NAN)?.is_finite())));
    global_function("", "escape", escape);
    global_function("", "unescape", unescape);
    global_function("", "encodeURIComponent", |_, a| ok_str(&encode(arg_str(a, 0)?, URI_UNESCAPED)));
    global_function("", "encodeURI", |_, a| {
        ok_str(&encode(arg_str(a, 0)?, &format!("{}{}", URI_UNESCAPED, URI_RESERVED)))
    });
    global_function("", "decodeURIComponent", |_, a| ok_str(&decode(arg_str(a, 0)?)));
    global_function("", "decodeURI", |_, a| ok_str(&decode(arg_str(a, 0)?)));
    global_function("", "isXMLName", |_, _| Ok(Val::FALSE));
    global_const("", "NaN", Val::NAN);
    global_const("", "Infinity", Val::num(f64::INFINITY));
    global_const("", "undefined", Val::UNDEF);

    global_function("flash.utils", "getTimer", |_, _| Ok(Val::int(crate::vm::now_ms() as i32)));
    global_function("flash.utils", "getQualifiedClassName", |_, a| ok_str(&class_name_of(arg(a, 0))));
    global_function("flash.utils", "getQualifiedSuperclassName", |_, a| {
        let v = arg(a, 0);
        let c = match v.as_obj().map(|o| &o.kind) {
            Some(ObjKind::Class(c)) => *c,
            Some(_) => v.as_obj().unwrap().class,
            None => props::prim_class(v),
        };
        let s = if c.is_null() { std::ptr::null_mut() } else { unsafe { (*c).sup } };
        if s.is_null() {
            Ok(Val::NULL)
        } else {
            ok_str(unsafe { &(*s).full_name })
        }
    });
}
