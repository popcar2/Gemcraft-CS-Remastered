//! Number, int, uint and Boolean.

use super::*;
use crate::conv::{number_to_string, number_to_string_radix};
use crate::errors::{throw_error, ErrKind};

fn this_num(this: Val) -> RF<f64> {
    if this.is_number() {
        return Ok(this.numv());
    }
    conv::to_number(this)
}

/// Round the exact decimal expansion of |x| to `digits` fractional digits,
/// ties going up (ECMAScript: "let n be the larger").
fn fixed_digits(x: f64, digits: usize) -> String {
    let exact = format!("{:.1100}", x.abs());
    let (int_part, frac) = exact.split_once('.').unwrap();
    let mut d: Vec<u8> = int_part.bytes().chain(frac.bytes().take(digits)).collect();
    let next = frac.as_bytes().get(digits).copied().unwrap_or(b'0');
    if next >= b'5' {
        let mut i = d.len();
        loop {
            if i == 0 {
                d.insert(0, b'1');
                break;
            }
            i -= 1;
            if d[i] == b'9' {
                d[i] = b'0';
            } else {
                d[i] += 1;
                break;
            }
        }
    }
    let int_len = d.len() - digits;
    let mut s = String::from_utf8(d[..int_len].to_vec()).unwrap();
    if digits > 0 {
        s.push('.');
        s.push_str(std::str::from_utf8(&d[int_len..]).unwrap());
    }
    s
}

pub fn to_fixed(x: f64, digits: usize) -> String {
    if !x.is_finite() || x.abs() >= 1e21 {
        return number_to_string(x);
    }
    let s = fixed_digits(x, digits);
    // ECMAScript: the sign is kept even when the digits round to zero
    if x < 0.0 {
        format!("-{}", s)
    } else {
        s
    }
}

pub fn to_exponential(x: f64, digits: usize) -> String {
    if !x.is_finite() {
        return number_to_string(x);
    }
    let s = format!("{:.*e}", digits, x.abs());
    let (m, e) = s.split_once('e').unwrap();
    let e: i32 = e.parse().unwrap();
    format!("{}{}e{}{}", if x < 0.0 { "-" } else { "" }, m, if e < 0 { '-' } else { '+' }, e.abs())
}

pub fn to_precision(x: f64, p: usize) -> String {
    if !x.is_finite() {
        return number_to_string(x);
    }
    if x == 0.0 {
        return to_fixed(0.0, p.saturating_sub(1));
    }
    let e = x.abs().log10().floor() as i32;
    // exponent after rounding to p significant digits
    let rounded = format!("{:.*e}", p - 1, x.abs());
    let e2: i32 = rounded.split_once('e').unwrap().1.parse().unwrap_or(e);
    if e2 < -6 || e2 >= p as i32 {
        to_exponential(x, p - 1)
    } else {
        to_fixed(x, (p as i32 - 1 - e2).max(0) as usize)
    }
}

fn number_to_string_m(this: Val, a: &[Val]) -> R {
    let x = this_num(this)?;
    let radix = match a.first() {
        Some(v) if !v.is_undef() => conv::to_int32(*v)?,
        _ => 10,
    };
    if !(2..=36).contains(&radix) {
        return Err(throw_error(ErrKind::Range, "Error #1003: The radix argument must be between 2 and 36"));
    }
    ok_str(&number_to_string_radix(x, radix as u32))
}

fn add_number_methods(c: *mut ClassRt) {
    method(c, "toString", number_to_string_m);
    method(c, "toLocaleString", number_to_string_m);
    method(c, "valueOf", |this, _| Ok(this));
    method(c, "toFixed", |this, a| {
        let d = arg_int(a, 0, 0)?;
        if !(0..=20).contains(&d) {
            return Err(throw_error(ErrKind::Range, "Error #1002: Number.toFixed has a range of 0 to 20."));
        }
        ok_str(&to_fixed(this_num(this)?, d as usize))
    });
    method(c, "toExponential", |this, a| {
        let d = arg_int(a, 0, 0)?;
        if !(0..=20).contains(&d) {
            return Err(throw_error(ErrKind::Range, "Error #1002: Number.toExponential has a range of 0 to 20."));
        }
        ok_str(&to_exponential(this_num(this)?, d as usize))
    });
    method(c, "toPrecision", |this, a| {
        let x = this_num(this)?;
        if arg(a, 0).is_undef() {
            return ok_str(&number_to_string(x));
        }
        let p = arg_int(a, 0, 0)?;
        if !(1..=21).contains(&p) {
            return Err(throw_error(ErrKind::Range, "Error #1002: Number.toPrecision has a range of 1 to 21."));
        }
        ok_str(&to_precision(x, p as usize))
    });
}

pub fn install() {
    let vm_ = vm();
    let object = vm_.core.object;

    let number = define_class("", "Number", object);
    unsafe {
        (*number).builtin = Builtin::Number;
        (*number).call_fn = Some(|_, a| Ok(Val::num(if a.is_empty() { 0.0 } else { conv::to_number(a[0])? })));
    }
    add_number_methods(number);
    sconst(number, "MAX_VALUE", Val::num(f64::MAX));
    sconst(number, "MIN_VALUE", Val::num(5e-324));
    sconst(number, "NaN", Val::NAN);
    sconst(number, "NEGATIVE_INFINITY", Val::num(f64::NEG_INFINITY));
    sconst(number, "POSITIVE_INFINITY", Val::num(f64::INFINITY));
    vm_.core.number = number;

    let int = define_class("", "int", object);
    unsafe {
        (*int).builtin = Builtin::Int;
        (*int).call_fn = Some(|_, a| Ok(Val::int(if a.is_empty() { 0 } else { conv::to_int32(a[0])? })));
    }
    add_number_methods(int);
    sconst(int, "MAX_VALUE", Val::int(i32::MAX));
    sconst(int, "MIN_VALUE", Val::int(i32::MIN));
    vm_.core.int = int;

    let uint = define_class("", "uint", object);
    unsafe {
        (*uint).builtin = Builtin::Uint;
        (*uint).call_fn = Some(|_, a| Ok(Val::uint(if a.is_empty() { 0 } else { conv::to_uint32(a[0])? })));
    }
    add_number_methods(uint);
    sconst(uint, "MAX_VALUE", Val::uint(u32::MAX));
    sconst(uint, "MIN_VALUE", Val::int(0));
    vm_.core.uint = uint;

    let boolean = define_class("", "Boolean", object);
    unsafe {
        (*boolean).builtin = Builtin::Boolean;
        (*boolean).call_fn = Some(|_, a| Ok(Val::bool(conv::to_bool(arg(a, 0)))));
    }
    method(boolean, "toString", |this, _| ok_str(if conv::to_bool(this) { "true" } else { "false" }));
    method(boolean, "valueOf", |this, _| Ok(Val::bool(conv::to_bool(this))));
    vm_.core.boolean = boolean;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed() {
        assert_eq!(to_fixed(0.5, 0), "1");
        assert_eq!(to_fixed(2.5, 0), "3");
        assert_eq!(to_fixed(1.005, 2), "1.00"); // 1.005 is below the tie in binary
        assert_eq!(to_fixed(1.25, 1), "1.3");
        assert_eq!(to_fixed(-1.25, 1), "-1.3");
        assert_eq!(to_fixed(-0.0001, 2), "-0.00");
        assert_eq!(to_fixed(99.99, 1), "100.0");
        assert_eq!(to_fixed(123.0, 2), "123.00");
    }

    #[test]
    fn precision() {
        assert_eq!(to_precision(123.456, 4), "123.5");
        assert_eq!(to_precision(0.000123, 2), "0.00012");
        assert_eq!(to_precision(123456.0, 2), "1.2e+5");
    }
}
