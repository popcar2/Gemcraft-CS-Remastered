//! AS3 type conversions and operators (ECMAScript semantics).

use crate::gc::{Str, Val, V};
use crate::object::{ObjKind, Thrown};
use crate::props;
use crate::vm::vm;

pub type RF<T> = Result<T, Thrown>;

// ------------------------------------------------------------------ ToNumber

pub fn str_to_number(c: &[u16]) -> f64 {
    let is_ws = |x: u16| {
        matches!(x, 0x09 | 0x0A | 0x0B | 0x0C | 0x0D | 0x20 | 0xA0 | 0x2028 | 0x2029 | 0xFEFF)
    };
    let mut a = 0;
    let mut b = c.len();
    while a < b && is_ws(c[a]) {
        a += 1;
    }
    while b > a && is_ws(c[b - 1]) {
        b -= 1;
    }
    if a == b {
        return 0.0;
    }
    let s: String = match String::from_utf16(&c[a..b]) {
        Ok(s) => s,
        Err(_) => return f64::NAN,
    };
    let (neg, body) = match s.as_bytes()[0] {
        b'-' => (true, &s[1..]),
        b'+' => (false, &s[1..]),
        _ => (false, &s[..]),
    };
    let v = if body == "Infinity" {
        f64::INFINITY
    } else if body.len() > 2 && (body.starts_with("0x") || body.starts_with("0X")) {
        let mut v = 0.0f64;
        for ch in body[2..].chars() {
            match ch.to_digit(16) {
                Some(d) => v = v * 16.0 + d as f64,
                None => return f64::NAN,
            }
        }
        v
    } else {
        // validate decimal literal: digits [. digits] [e[+-]digits]
        let bytes = body.as_bytes();
        let mut i = 0;
        let mut digits = 0;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
            digits += 1;
        }
        if i < bytes.len() && bytes[i] == b'.' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
                digits += 1;
            }
        }
        if digits == 0 {
            return f64::NAN;
        }
        if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
            i += 1;
            if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
                i += 1;
            }
            let st = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if st == i {
                return f64::NAN;
            }
        }
        if i != bytes.len() {
            return f64::NAN;
        }
        body.parse::<f64>().unwrap_or(f64::NAN)
    };
    if neg {
        -v
    } else {
        v
    }
}

pub fn to_number(v: Val) -> RF<f64> {
    Ok(match v.view() {
        V::Num(d) => d,
        V::Int(i) => i as f64,
        V::Undef => f64::NAN,
        V::Null => 0.0,
        V::Bool(b) => b as i32 as f64,
        V::Str(s) => str_to_number(&s.chars),
        V::Obj(_) => {
            let p = to_primitive(v, Hint::Number)?;
            return to_number(p);
        }
    })
}

#[inline]
pub fn f64_to_i32(d: f64) -> i32 {
    if d.is_finite() && d > -2147483649.0 && d < 2147483648.0 {
        return d as i32;
    }
    if !d.is_finite() {
        return 0;
    }
    let m = d.trunc() % 4294967296.0;
    let m = if m < 0.0 { m + 4294967296.0 } else { m };
    m as u64 as u32 as i32
}

pub fn to_int32(v: Val) -> RF<i32> {
    if v.is_int() {
        return Ok(v.as_i32());
    }
    Ok(f64_to_i32(to_number(v)?))
}

pub fn to_uint32(v: Val) -> RF<u32> {
    Ok(to_int32(v)? as u32)
}

pub fn to_bool(v: Val) -> bool {
    match v.view() {
        V::Bool(b) => b,
        V::Int(i) => i != 0,
        V::Num(d) => !(d == 0.0 || d.is_nan()),
        V::Str(s) => !s.is_empty(),
        V::Obj(_) => true,
        V::Undef | V::Null => false,
    }
}

// ------------------------------------------------------------------ ToString

/// ECMAScript Number::toString(10)
pub fn number_to_string(d: f64) -> String {
    if d.is_nan() {
        return "NaN".into();
    }
    if d == 0.0 {
        return "0".into();
    }
    if d.is_infinite() {
        return if d > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    if d.fract() == 0.0 && d.abs() < 1e21 && d.abs() < 9007199254740992.0 {
        return format!("{}", d as i64);
    }
    // shortest round-trip digits
    let sci = format!("{:e}", d.abs());
    let (mant, exp) = sci.split_once('e').unwrap();
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let k = digits.len() as i32;
    let n = exp.parse::<i32>().unwrap() + 1;
    let mut out = String::new();
    if d < 0.0 {
        out.push('-');
    }
    if k <= n && n <= 21 {
        out.push_str(&digits);
        out.extend(std::iter::repeat('0').take((n - k) as usize));
    } else if 0 < n && n <= 21 {
        out.push_str(&digits[..n as usize]);
        out.push('.');
        out.push_str(&digits[n as usize..]);
    } else if -6 < n && n <= 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat('0').take((-n) as usize));
        out.push_str(&digits);
    } else {
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        let e = n - 1;
        out.push(if e < 0 { '-' } else { '+' });
        out.push_str(&e.abs().to_string());
    }
    out
}

pub fn number_to_string_radix(d: f64, radix: u32) -> String {
    if radix == 10 || !(2..=36).contains(&radix) {
        return number_to_string(d);
    }
    if d.is_nan() {
        return "NaN".into();
    }
    if d.is_infinite() {
        return if d > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    let neg = d < 0.0;
    let mut iv = d.abs().trunc();
    let mut s = Vec::new();
    if iv == 0.0 {
        s.push(b'0');
    }
    while iv >= 1.0 {
        let dgt = (iv % radix as f64) as usize;
        s.push(b"0123456789abcdefghijklmnopqrstuvwxyz"[dgt]);
        iv = (iv / radix as f64).trunc();
    }
    if neg {
        s.push(b'-');
    }
    s.reverse();
    String::from_utf8(s).unwrap()
}

pub fn to_str(v: Val) -> RF<*mut Str> {
    let vm_ = vm();
    Ok(match v.view() {
        V::Str(_) => v.str_ptr(),
        V::Undef => vm_.intern("undefined"),
        V::Null => vm_.intern("null"),
        V::Bool(b) => vm_.intern(if b { "true" } else { "false" }),
        V::Int(i) => {
            if (0..10).contains(&i) {
                vm_.intern(&i.to_string())
            } else {
                vm_.new_str(&i.to_string())
            }
        }
        V::Num(d) => vm_.new_str(&number_to_string(d)),
        V::Obj(_) => {
            let p = to_primitive(v, Hint::String)?;
            return to_str(p);
        }
    })
}

/// `coerce_s`: null/undefined stay null
pub fn coerce_str(v: Val) -> RF<Val> {
    if v.is_nullish() {
        return Ok(Val::NULL);
    }
    Ok(Val::str(to_str(v)?))
}

pub fn to_rust_string(v: Val) -> RF<String> {
    Ok(unsafe { (*to_str(v)?).to_string_lossy() })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Hint {
    None,
    Number,
    String,
}

pub fn to_primitive(v: Val, hint: Hint) -> RF<Val> {
    let o = match v.as_obj() {
        Some(o) => o,
        None => return Ok(v),
    };
    // fast paths for common builtin kinds
    match &o.kind {
        ObjKind::Array(_) | ObjKind::Vector(_) if hint != Hint::Number => {
            return crate::builtins::array::join_value(v, ",").map(Val::str);
        }
        _ => {}
    }
    let names = &vm().names;
    let (first, second) =
        if hint == Hint::String { (names.to_string, names.value_of) } else { (names.value_of, names.to_string) };
    for name in [first, second] {
        let f = props::get_public(v, name)?;
        if props::is_callable(f) {
            let r = props::call_value(f, v, &[])?;
            if !r.is_obj() {
                return Ok(r);
            }
        }
    }
    Ok(vm().str_val("[object Object]"))
}

pub fn type_of(v: Val) -> &'static str {
    match v.view() {
        V::Undef => "undefined",
        V::Null => "object",
        V::Bool(_) => "boolean",
        V::Int(_) | V::Num(_) => "number",
        V::Str(_) => "string",
        V::Obj(o) => match o.kind {
            ObjKind::Function(_) => "function",
            _ => "object",
        },
    }
}

pub fn debug_string(v: Val) -> String {
    match v.view() {
        V::Undef => "undefined".into(),
        V::Null => "null".into(),
        V::Bool(b) => b.to_string(),
        V::Int(i) => i.to_string(),
        V::Num(d) => number_to_string(d),
        V::Str(s) => format!("{:?}", s.to_string_lossy()),
        V::Obj(o) => {
            if o.class.is_null() {
                "[object ?]".into()
            } else {
                match o.kind {
                    ObjKind::Class(c) => format!("[class {}]", unsafe { &(*c).full_name }),
                    _ => format!("[object {}]", o.class().full_name),
                }
            }
        }
    }
}

// ------------------------------------------------------------------ operators

pub fn strict_equals(a: Val, b: Val) -> bool {
    if a.is_number() && b.is_number() {
        return a.numv() == b.numv();
    }
    if a.0 == b.0 {
        return true;
    }
    match (a.view(), b.view()) {
        (V::Str(x), V::Str(y)) => x.chars == y.chars,
        (V::Obj(x), V::Obj(y)) => match (&x.kind, &y.kind) {
            // method closures of the same method on the same receiver are equal
            (ObjKind::Function(f), ObjKind::Function(g)) => match (f.bound_this, g.bound_this) {
                (Some(t1), Some(t2)) => same_func(&f.method.f, &g.method.f) && strict_equals(t1, t2),
                _ => false,
            },
            _ => false,
        },
        _ => false,
    }
}

fn same_func(a: &crate::object::Func, b: &crate::object::Func) -> bool {
    use crate::object::Func::*;
    match (a, b) {
        (Compiled(_, x), Compiled(_, y)) => x == y,
        (Native(f, _), Native(g, _)) => *f as usize == *g as usize,
        _ => false,
    }
}

pub fn equals(a: Val, b: Val) -> RF<bool> {
    if a.is_number() && b.is_number() {
        return Ok(a.numv() == b.numv());
    }
    let same_type = std::mem::discriminant(&a.view()) == std::mem::discriminant(&b.view());
    if same_type {
        return Ok(strict_equals(a, b));
    }
    if a.is_nullish() && b.is_nullish() {
        return Ok(true);
    }
    if a.is_nullish() || b.is_nullish() {
        return Ok(false);
    }
    if a.is_number() && b.is_str() {
        return Ok(a.numv() == to_number(b)?);
    }
    if a.is_str() && b.is_number() {
        return Ok(to_number(a)? == b.numv());
    }
    if a.is_bool() {
        return equals(Val::int(a.as_bool() as i32), b);
    }
    if b.is_bool() {
        return equals(a, Val::int(b.as_bool() as i32));
    }
    if (a.is_number() || a.is_str()) && b.is_obj() {
        return equals(a, to_primitive(b, Hint::None)?);
    }
    if a.is_obj() && (b.is_number() || b.is_str()) {
        return equals(to_primitive(a, Hint::None)?, b);
    }
    Ok(false)
}

/// a < b: 0 false, 1 true, 2 undefined
pub fn less_than(a: Val, b: Val) -> RF<u64> {
    if a.is_number() && b.is_number() {
        let (x, y) = (a.numv(), b.numv());
        if x.is_nan() || y.is_nan() {
            return Ok(2);
        }
        return Ok((x < y) as u64);
    }
    let pa = to_primitive(a, Hint::Number)?;
    let pb = to_primitive(b, Hint::Number)?;
    if let (Some(x), Some(y)) = (pa.as_str(), pb.as_str()) {
        return Ok((x.chars < y.chars) as u64);
    }
    let (x, y) = (to_number(pa)?, to_number(pb)?);
    if x.is_nan() || y.is_nan() {
        return Ok(2);
    }
    Ok((x < y) as u64)
}

pub fn concat(a: *mut Str, b: *mut Str) -> *mut Str {
    unsafe {
        if (*a).is_empty() {
            return b;
        }
        if (*b).is_empty() {
            return a;
        }
        let mut v = Vec::with_capacity((*a).len() + (*b).len());
        v.extend_from_slice(&(*a).chars);
        v.extend_from_slice(&(*b).chars);
        vm().new_str16(v)
    }
}

pub fn add(a: Val, b: Val) -> RF<Val> {
    if a.is_number() && b.is_number() {
        if a.is_int() && b.is_int() {
            return Ok(Val::number(a.as_i32() as f64 + b.as_i32() as f64));
        }
        return Ok(Val::num(a.numv() + b.numv()));
    }
    if a.is_str() && b.is_str() {
        return Ok(Val::str(concat(a.str_ptr(), b.str_ptr())));
    }
    let pa = to_primitive(a, Hint::None)?;
    let pb = to_primitive(b, Hint::None)?;
    if pa.is_str() || pb.is_str() {
        return Ok(Val::str(concat(to_str(pa)?, to_str(pb)?)));
    }
    Ok(Val::num(to_number(pa)? + to_number(pb)?))
}

/// Coerce to a slot/parameter kind (abi::K_*).
pub fn coerce_kind(v: Val, kind: u8) -> RF<Val> {
    Ok(match kind {
        abi::K_INT => Val::int(to_int32(v)?),
        abi::K_UINT => Val::uint(to_uint32(v)?),
        abi::K_NUMBER => {
            if v.is_double() {
                v
            } else {
                Val::num(to_number(v)?)
            }
        }
        abi::K_BOOLEAN => Val::bool(to_bool(v)),
        abi::K_STRING => coerce_str(v)?,
        abi::K_OBJECT => {
            if v.is_undef() {
                Val::NULL
            } else {
                v
            }
        }
        _ => v,
    })
}
