//! Array, and the sort shared with Vector.

use std::cmp::Ordering;

use super::*;
use crate::errors::{throw_error, ErrKind};
use crate::props;

pub const CASEINSENSITIVE: i32 = 1;
pub const DESCENDING: i32 = 2;
pub const UNIQUESORT: i32 = 4;
pub const RETURNINDEXEDARRAY: i32 = 8;
pub const NUMERIC: i32 = 16;

pub fn items(this: Val) -> RF<&'static mut Vec<Val>> {
    match this.as_obj().map(|o| &mut o.kind) {
        Some(ObjKind::Array(a)) => Ok(a),
        Some(ObjKind::Vector(v)) => Ok(&mut v.items),
        _ => Err(throw_error(ErrKind::Type, "Error #1034: Type Coercion failed: not an Array.")),
    }
}

fn snapshot(this: Val) -> RF<Vec<Val>> {
    Ok(items(this)?.clone())
}

pub fn join_value(v: Val, sep: &str) -> RF<*mut Str> {
    let list = snapshot(v)?;
    let sep16: Vec<u16> = sep.encode_utf16().collect();
    join(&list, &sep16)
}

pub fn join(list: &[Val], sep: &[u16]) -> RF<*mut Str> {
    let mut out: Vec<u16> = Vec::new();
    for (i, v) in list.iter().enumerate() {
        if i > 0 {
            out.extend_from_slice(sep);
        }
        if !v.is_nullish() {
            out.extend_from_slice(unsafe { &(*conv::to_str(*v)?).chars });
        }
    }
    Ok(vm().new_str16(out))
}

/// Relative start/end as used by slice/splice.
pub fn rel_index(v: Val, len: usize, default: f64) -> RF<usize> {
    let d = if v.is_undef() { default } else { conv::to_number(v)? };
    let d = if d.is_nan() { 0.0 } else { d.trunc() };
    Ok(if d < 0.0 { (len as f64 + d).max(0.0) as usize } else { d.min(len as f64) as usize })
}

// ------------------------------------------------------------------ sorting

/// Port of the avmplus QuickSort (via Ruffle). Matches Flash's order for
/// elements that compare equal, which a stable sort would not.
pub fn qsort<T, E>(slice: &mut [T], cmp: &mut impl FnMut(&T, &T) -> Result<Ordering, E>) -> Result<(), E> {
    match slice {
        [] | [_] => return Ok(()),
        [a, b] => {
            if cmp(a, b)?.is_gt() {
                std::mem::swap(a, b);
            }
            return Ok(());
        }
        [a, b, c] => {
            if cmp(a, b)?.is_gt() {
                std::mem::swap(a, b);
            }
            if cmp(b, c)?.is_gt() {
                std::mem::swap(b, c);
                if cmp(a, b)?.is_gt() {
                    std::mem::swap(a, b);
                }
            }
            return Ok(());
        }
        _ => {}
    }
    slice.swap(0, slice.len() / 2);
    let mut left = 0;
    let mut right = slice.len();
    loop {
        loop {
            left += 1;
            if left >= slice.len() || cmp(&slice[left], &slice[0])?.is_gt() {
                break;
            }
        }
        loop {
            right -= 1;
            if right == 0 || cmp(&slice[right], &slice[0])?.is_lt() {
                break;
            }
        }
        if right < left {
            break;
        }
        slice.swap(left, right);
    }
    slice.swap(0, right);
    let (fst, snd) = slice.split_at_mut(left);
    let mut fst = &mut fst[..right];
    let mut snd = snd;
    if fst.len() >= snd.len() {
        std::mem::swap(&mut fst, &mut snd);
    }
    qsort(fst, cmp)?;
    qsort(snd, cmp)
}

/// `slice[0]` as `qsort` leaves it, the rest in some order: the same steps,
/// but only into the part that holds the first place (the parts are sorted
/// apart, so the others do not change it).
pub fn qsort_first<T, E>(mut slice: &mut [T], cmp: &mut impl FnMut(&T, &T) -> Result<Ordering, E>) -> Result<(), E> {
    loop {
        if slice.len() <= 3 {
            return qsort(slice, cmp);
        }
        slice.swap(0, slice.len() / 2);
        let mut left = 0;
        let mut right = slice.len();
        loop {
            loop {
                left += 1;
                if left >= slice.len() || cmp(&slice[left], &slice[0])?.is_gt() {
                    break;
                }
            }
            loop {
                right -= 1;
                if right == 0 || cmp(&slice[right], &slice[0])?.is_lt() {
                    break;
                }
            }
            if right < left {
                break;
            }
            slice.swap(left, right);
        }
        slice.swap(0, right);
        if right == 0 {
            return Ok(());
        }
        slice = &mut slice[..right];
    }
}

// Each key as one integer ordered as the comparison below orders
// them (equal integers: equal), so the sort makes the same
// comparisons with the same results: undefined elements last (all
// equal), then NaN after the numbers (before them, descending), -0
// equal to 0.
pub(crate) fn sort_key(x: f64, undef: bool, desc: bool) -> u64 {
    const NAN: u64 = u64::MAX - 1;
    if undef {
        return u64::MAX;
    }
    let k = if x.is_nan() {
        NAN
    } else {
        let b = (x + 0.0).to_bits(); // (-0 + 0 = +0)
        if b >> 63 == 0 { b | 1 << 63 } else { !b }
    };
    // (numbers' keys are below NAN: the largest, +Infinity, is 0xFFF0 << 48)
    if desc { NAN - k } else { k }
}

pub fn cmp_numeric(a: Val, b: Val) -> RF<Ordering> {
    let (x, y) = (conv::to_number(a)?, conv::to_number(b)?);
    Ok(match (x.is_nan(), y.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        _ => x.partial_cmp(&y).unwrap(),
    })
}

fn lower16(c: u16) -> u16 {
    char::from_u32(c as u32)
        .and_then(|ch| {
            let mut l = ch.to_lowercase();
            let f = l.next()?;
            if l.next().is_none() && (f as u32) < 0x10000 {
                Some(f as u16)
            } else {
                None
            }
        })
        .unwrap_or(c)
}

pub fn cmp_string(a: Val, b: Val, case_insensitive: bool) -> RF<Ordering> {
    let (x, y) = unsafe { (&*conv::to_str(a)?, &*conv::to_str(b)?) };
    if case_insensitive {
        Ok(x.chars.iter().map(|&c| lower16(c)).cmp(y.chars.iter().map(|&c| lower16(c))))
    } else {
        Ok(x.chars.cmp(&y.chars))
    }
}

pub fn cmp_with(f: Val, a: Val, b: Val) -> RF<Ordering> {
    let r = conv::to_number(props::call_value(f, Val::NULL, &[a, b])?)?;
    Ok(if r > 0.0 {
        Ordering::Greater
    } else if r < 0.0 {
        Ordering::Less
    } else {
        Ordering::Equal
    })
}

/// Sort (index, value) pairs. Returns false if UNIQUESORT found equal elements.
pub fn sort_pairs(
    values: &mut [(usize, Val)],
    options: i32,
    mut f: impl FnMut(Val, Val) -> RF<Ordering>,
) -> RF<bool> {
    let mut unique = true;
    qsort(values, &mut |(_, a): &(usize, Val), (_, b): &(usize, Val)| -> RF<Ordering> {
        match (a.is_undef(), b.is_undef()) {
            (true, true) => {
                unique = false;
                return Ok(Ordering::Equal);
            }
            (true, false) => return Ok(Ordering::Greater),
            (false, true) => return Ok(Ordering::Less),
            _ => {}
        }
        let c = f(*a, *b)?;
        Ok(if c == Ordering::Equal {
            unique = false;
            c
        } else if options & DESCENDING != 0 {
            c.reverse()
        } else {
            c
        })
    })?;
    Ok(options & UNIQUESORT == 0 || unique)
}

fn finish_sort(this: Val, values: Vec<(usize, Val)>, options: i32, ok: bool) -> R {
    if !ok {
        return Ok(Val::int(0));
    }
    if options & RETURNINDEXEDARRAY != 0 {
        let idx = values.iter().map(|(i, _)| Val::int(*i as i32)).collect();
        return Ok(Val::obj(vm().new_array(idx)));
    }
    let list = items(this)?;
    *list = values.into_iter().map(|(_, v)| v).collect();
    Ok(this)
}

fn sort(this: Val, a: &[Val]) -> R {
    let (f, options) = match (a.first(), a.get(1)) {
        (Some(f), o) if props::is_callable(*f) => (Some(*f), o.map(|v| conv::to_int32(*v)).transpose()?.unwrap_or(0)),
        (Some(o), _) if o.is_number() => (None, conv::to_int32(*o)?),
        _ => (None, 0),
    };
    let mut values: Vec<(usize, Val)> = snapshot(this)?.into_iter().enumerate().collect();
    let ok = match f {
        Some(f) => sort_pairs(&mut values, options, |x, y| cmp_with(f, x, y))?,
        None if options & NUMERIC != 0 => sort_pairs(&mut values, options, cmp_numeric)?,
        None => sort_pairs(&mut values, options, |x, y| cmp_string(x, y, options & CASEINSENSITIVE != 0))?,
    };
    finish_sort(this, values, options, ok)
}

fn sort_on(this: Val, a: &[Val]) -> R {
    let names_v = arg(a, 0);
    let names: Vec<*mut Str> = match names_v.as_obj().map(|o| &o.kind) {
        Some(ObjKind::Array(l)) => {
            let l = l.clone();
            let mut out = vec![];
            for v in l {
                let s = conv::to_str(v)?;
                out.push(vm().intern_ptr(s));
            }
            out
        }
        _ => {
            let s = conv::to_str(names_v)?;
            vec![vm().intern_ptr(s)]
        }
    };
    let opts_v = arg(a, 1);
    let mut opts: Vec<i32> = match opts_v.as_obj().map(|o| &o.kind) {
        Some(ObjKind::Array(l)) => {
            let l = l.clone();
            l.into_iter().map(conv::to_int32).collect::<RF<_>>()?
        }
        _ if opts_v.is_undef() => vec![0],
        _ => vec![conv::to_int32(opts_v)?],
    };
    if opts.is_empty() {
        opts.push(0);
    }
    while opts.len() < names.len() {
        opts.push(*opts.last().unwrap());
    }
    let first = opts[0] & (UNIQUESORT | RETURNINDEXEDARRAY);
    let mut values: Vec<(usize, Val)> = snapshot(this)?.into_iter().enumerate().collect();
    // one numeric key (sorting by position, depth...): keys kept beside the
    // values, so comparing reads no other memory. Same sort, same
    // comparison results as below, so the same order.
    if names.len() == 1 && opts[0] & NUMERIC != 0 {
        let (n, desc) = (names[0], opts[0] & DESCENDING != 0);
        if values.len() < u32::MAX as usize {
            let mut rows: Vec<(u64, u32)> = Vec::with_capacity(values.len());
            for &(i, x) in &values {
                let f = if x.is_nullish() { Val::UNDEF } else { props::get_public(x, n)? };
                rows.push((sort_key(conv::to_number(f)?, x.is_undef(), desc), i as u32));
            }
            let mut unique = true;
            qsort(&mut rows, &mut |&(x, _): &(u64, u32), &(y, _): &(u64, u32)| -> RF<Ordering> {
                let c = x.cmp(&y);
                unique &= c != Ordering::Equal;
                Ok(c)
            })?;
            let values = rows.into_iter().map(|(_, i)| values[i as usize]).collect();
            let ok = first & UNIQUESORT == 0 || unique;
            return finish_sort(this, values, first, ok);
        }
        let mut rows: Vec<(f64, usize, Val)> = Vec::with_capacity(values.len());
        for &(i, x) in &values {
            let f = if x.is_nullish() { Val::UNDEF } else { props::get_public(x, n)? };
            rows.push((conv::to_number(f)?, i, x));
        }
        let mut unique = true;
        qsort(&mut rows, &mut |&(x, _, a): &(f64, usize, Val), &(y, _, b): &(f64, usize, Val)| -> RF<Ordering> {
            match (a.is_undef(), b.is_undef()) {
                (true, true) => {
                    unique = false;
                    return Ok(Ordering::Equal);
                }
                (true, false) => return Ok(Ordering::Greater),
                (false, true) => return Ok(Ordering::Less),
                _ => {}
            }
            let c = match (x.is_nan(), y.is_nan()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                _ => x.partial_cmp(&y).unwrap(),
            };
            if c != Ordering::Equal {
                return Ok(if desc { c.reverse() } else { c });
            }
            unique = false;
            Ok(Ordering::Equal)
        })?;
        let values = rows.into_iter().map(|(_, i, x)| (i, x)).collect();
        let ok = first & UNIQUESORT == 0 || unique;
        return finish_sort(this, values, first, ok);
    }
    // read and convert every key once, not at every comparison
    enum Key {
        Num(f64),
        Text(Vec<u16>),
    }
    let mut keys: Vec<Vec<Key>> = Vec::with_capacity(values.len());
    for &(_, x) in &values {
        let mut row = Vec::with_capacity(names.len());
        for (n, o) in names.iter().zip(opts.iter()) {
            let f = if x.is_nullish() { Val::UNDEF } else { props::get_public(x, *n)? };
            row.push(if o & NUMERIC != 0 {
                Key::Num(conv::to_number(f)?)
            } else {
                let s = unsafe { &*conv::to_str(f)? };
                Key::Text(if o & CASEINSENSITIVE != 0 { s.chars.iter().map(|&c| lower16(c)).collect() } else { s.chars.to_vec() })
            });
        }
        keys.push(row);
    }
    let mut unique = true;
    qsort(&mut values, &mut |&(i, a): &(usize, Val), &(j, b): &(usize, Val)| -> RF<Ordering> {
        match (a.is_undef(), b.is_undef()) {
            (true, true) => {
                unique = false;
                return Ok(Ordering::Equal);
            }
            (true, false) => return Ok(Ordering::Greater),
            (false, true) => return Ok(Ordering::Less),
            _ => {}
        }
        for ((kx, ky), o) in keys[i].iter().zip(&keys[j]).zip(opts.iter()) {
            let c = match (kx, ky) {
                (Key::Num(x), Key::Num(y)) => match (x.is_nan(), y.is_nan()) {
                    (true, true) => Ordering::Equal,
                    (true, false) => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    _ => x.partial_cmp(y).unwrap(),
                },
                (Key::Text(x), Key::Text(y)) => x.cmp(y),
                _ => Ordering::Equal,
            };
            if c != Ordering::Equal {
                return Ok(if o & DESCENDING != 0 { c.reverse() } else { c });
            }
        }
        unique = false;
        Ok(Ordering::Equal)
    })?;
    let ok = first & UNIQUESORT == 0 || unique;
    finish_sort(this, values, first, ok)
}

// ------------------------------------------------------------------ iteration helpers

/// Calls `f(item, index, this)` for each element, re-reading the live array.
pub fn each(this: Val, a: &[Val], mut visit: impl FnMut(Val, Val) -> RF<bool>) -> RF<()> {
    let f = arg(a, 0);
    let this_arg = arg(a, 1);
    let mut i = 0;
    loop {
        let item = match items(this)?.get(i) {
            Some(v) => *v,
            None => break,
        };
        let r = props::call_value(f, this_arg, &[item, Val::int(i as i32), this])?;
        if !visit(item, r)? {
            break;
        }
        i += 1;
    }
    Ok(())
}

fn index_of(this: Val, a: &[Val], last: bool) -> R {
    let x = arg(a, 0);
    // an object (not a bound method closure) is strictly equal only to
    // itself: compare the bits, without reading (or copying) the elements.
    // (Only when the start position converts without running code.)
    let plain = x.as_obj().is_some_and(|o| !matches!(&o.kind, ObjKind::Function(f) if f.bound_this.is_some()));
    if plain && (a.len() < 2 || a[1].is_number()) {
        let list: &[Val] = items(this)?;
        let len = list.len();
        if last {
            let from = if a.len() > 1 { conv::to_number(a[1])? } else { f64::INFINITY };
            let from = if from < 0.0 { len as f64 + from } else { from };
            if from < 0.0 || len == 0 {
                return Ok(Val::int(-1));
            }
            let start = (from.min(len as f64 - 1.0)) as isize;
            if start < 0 {
                return Ok(Val::int(-1));
            }
            let i = list[..=start as usize].iter().rposition(|v| v.0 == x.0);
            return Ok(Val::int(i.map_or(-1, |i| i as i32)));
        }
        let from = rel_index(arg(a, 1), len, 0.0)?;
        let i = list[from..].iter().position(|v| v.0 == x.0);
        return Ok(Val::int(i.map_or(-1, |i| (i + from) as i32)));
    }
    let list = snapshot(this)?;
    let len = list.len();
    if last {
        let from = if a.len() > 1 { conv::to_number(a[1])? } else { f64::INFINITY };
        let from = if from < 0.0 { len as f64 + from } else { from };
        if from < 0.0 {
            return Ok(Val::int(-1));
        }
        let start = (from.min(len as f64 - 1.0)) as isize;
        for i in (0..=start).rev() {
            if conv::strict_equals(list[i as usize], x) {
                return Ok(Val::int(i as i32));
            }
        }
    } else {
        let from = rel_index(arg(a, 1), len, 0.0)?;
        for (i, v) in list.iter().enumerate().skip(from) {
            if conv::strict_equals(*v, x) {
                return Ok(Val::int(i as i32));
            }
        }
    }
    Ok(Val::int(-1))
}

fn splice(this: Val, a: &[Val]) -> R {
    let len = items(this)?.len();
    if a.is_empty() {
        return Ok(Val::obj(vm().new_array(vec![])));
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
    let insert: Vec<Val> = if a.len() > 2 { a[2..].to_vec() } else { vec![] };
    let list = items(this)?;
    let removed: Vec<Val> = list.splice(start..start + count, insert).collect();
    Ok(Val::obj(vm().new_array(removed)))
}

fn concat(this: Val, a: &[Val]) -> R {
    let mut out = snapshot(this)?;
    for v in a {
        match v.as_obj().map(|o| &o.kind) {
            Some(ObjKind::Array(l)) => out.extend_from_slice(l),
            _ => out.push(*v),
        }
    }
    Ok(Val::obj(vm().new_array(out)))
}

fn array_ctor(this: Val, a: &[Val]) -> R {
    let list = items(this)?;
    if a.len() == 1 && a[0].is_number() {
        let d = a[0].numv();
        if d < 0.0 || d.fract() != 0.0 || d > u32::MAX as f64 {
            return Err(throw_error(ErrKind::Range, &format!("Error #1005: Array index is not a positive integer ({}).", d)));
        }
        list.resize(d as usize, Val::UNDEF);
    } else {
        list.extend_from_slice(a);
    }
    Ok(Val::UNDEF)
}

pub fn install() {
    let vm_ = vm();
    let array = define_class("", "Array", vm_.core.object);
    unsafe {
        (*array).builtin = Builtin::Array;
        (*array).sealed = false;
        (*array).alloc = Some(|_| ObjKind::Array(Vec::new()));
        (*array).native_ctor = Some(array_ctor);
        (*array).call_fn = Some(|_, a| {
            let v = Val::obj(vm().new_array(vec![]));
            array_ctor(v, a)?;
            Ok(v)
        });
    }
    vm_.core.array = array;
    for (n, v) in [
        ("CASEINSENSITIVE", CASEINSENSITIVE),
        ("DESCENDING", DESCENDING),
        ("UNIQUESORT", UNIQUESORT),
        ("RETURNINDEXEDARRAY", RETURNINDEXEDARRAY),
        ("NUMERIC", NUMERIC),
    ] {
        sconst(array, n, Val::int(v));
    }
    accessor(
        array,
        "length",
        |this, _| Ok(Val::uint(items(this)?.len() as u32)),
        |this, a| {
            let n = conv::to_uint32(arg(a, 0))? as usize;
            items(this)?.resize(n, Val::UNDEF);
            Ok(Val::UNDEF)
        },
    );
    method(array, "push", |this, a| {
        let l = items(this)?;
        l.extend_from_slice(a);
        Ok(Val::uint(l.len() as u32))
    });
    method(array, "pop", |this, _| Ok(items(this)?.pop().unwrap_or(Val::UNDEF)));
    method(array, "shift", |this, _| {
        let l = items(this)?;
        Ok(if l.is_empty() { Val::UNDEF } else { l.remove(0) })
    });
    method(array, "unshift", |this, a| {
        let l = items(this)?;
        l.splice(0..0, a.iter().copied());
        Ok(Val::uint(l.len() as u32))
    });
    method(array, "insertAt", |this, a| {
        let l = items(this)?;
        let i = rel_index(arg(a, 0), l.len(), 0.0)?;
        items(this)?.insert(i, arg(a, 1));
        Ok(Val::UNDEF)
    });
    method(array, "removeAt", |this, a| {
        let len = items(this)?.len();
        let i = rel_index(arg(a, 0), len, 0.0)?;
        let l = items(this)?;
        Ok(if i < l.len() { l.remove(i) } else { Val::UNDEF })
    });
    method(array, "splice", splice);
    method(array, "slice", |this, a| {
        let l = snapshot(this)?;
        let s = rel_index(arg(a, 0), l.len(), 0.0)?;
        let e = rel_index(arg(a, 1), l.len(), l.len() as f64)?;
        let out = if s < e { l[s..e].to_vec() } else { vec![] };
        Ok(Val::obj(vm().new_array(out)))
    });
    method(array, "concat", concat);
    method(array, "join", |this, a| {
        let sep = if arg(a, 0).is_undef() { ",".to_string() } else { arg_string(a, 0)? };
        Ok(Val::str(join_value(this, &sep)?))
    });
    method(array, "toString", |this, _| Ok(Val::str(join_value(this, ",")?)));
    method(array, "toLocaleString", |this, _| Ok(Val::str(join_value(this, ",")?)));
    method(array, "reverse", |this, _| {
        items(this)?.reverse();
        Ok(this)
    });
    method(array, "indexOf", |this, a| index_of(this, a, false));
    method(array, "lastIndexOf", |this, a| index_of(this, a, true));
    method(array, "every", |this, a| {
        let mut r = true;
        each(this, a, |_, x| {
            r = conv::to_bool(x);
            Ok(r)
        })?;
        Ok(Val::bool(r))
    });
    method(array, "some", |this, a| {
        let mut r = false;
        each(this, a, |_, x| {
            r = conv::to_bool(x);
            Ok(!r)
        })?;
        Ok(Val::bool(r))
    });
    method(array, "forEach", |this, a| {
        each(this, a, |_, _| Ok(true))?;
        Ok(Val::UNDEF)
    });
    method(array, "map", |this, a| {
        let mut out = vec![];
        each(this, a, |_, x| {
            out.push(x);
            Ok(true)
        })?;
        Ok(Val::obj(vm().new_array(out)))
    });
    method(array, "filter", |this, a| {
        let mut out = vec![];
        each(this, a, |item, x| {
            if conv::to_bool(x) {
                out.push(item);
            }
            Ok(true)
        })?;
        Ok(Val::obj(vm().new_array(out)))
    });
    method(array, "sort", sort);
    method(array, "sortOn", sort_on);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qsort_first_is_qsorts_first() {
        let mut seed = 12345u64;
        for n in 0..400usize {
            for spread in [2u64, 5, 50, 1000] {
                let v: Vec<(u64, usize)> = (0..n)
                    .map(|i| {
                        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                        ((seed >> 33) % spread, i)
                    })
                    .collect();
                let (mut a, mut b) = (v.clone(), v.clone());
                qsort::<_, ()>(&mut a, &mut |x, y| Ok(x.0.cmp(&y.0))).unwrap();
                qsort_first::<_, ()>(&mut b, &mut |x, y| Ok(x.0.cmp(&y.0))).unwrap();
                assert_eq!(a.first(), b.first(), "n {n} spread {spread}");
            }
        }
    }

    #[test]
    fn qsort_orders_like_avmplus() {
        // values tagged with their original position to observe instability
        let mut v: Vec<(i32, usize)> = [3, 1, 2, 1, 3, 2, 1].iter().copied().zip(0..).collect();
        qsort::<_, ()>(&mut v, &mut |a, b| Ok(a.0.cmp(&b.0))).unwrap();
        let keys: Vec<i32> = v.iter().map(|x| x.0).collect();
        assert_eq!(keys, vec![1, 1, 1, 2, 2, 3, 3]);
    }

    /// sortOn's numeric keys give the comparison's results.
    #[test]
    fn sort_keys_compare_like_numbers() {
        let old = |x: f64, a: bool, y: f64, b: bool, desc: bool| match (a, b) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            _ => {
                let c = match (x.is_nan(), y.is_nan()) {
                    (true, true) => Ordering::Equal,
                    (true, false) => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    _ => x.partial_cmp(&y).unwrap(),
                };
                if desc { c.reverse() } else { c }
            }
        };
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let special = [0.0, -0.0, 1.0, -1.0, f64::NAN, -f64::NAN, f64::INFINITY, f64::NEG_INFINITY, f64::MIN_POSITIVE, -f64::MIN_POSITIVE, 5e-324, -5e-324, f64::MAX, f64::MIN];
        let mut vals: Vec<(f64, bool)> = special.iter().map(|&x| (x, false)).collect();
        vals.push((0.0, true));
        for _ in 0..300 {
            let r = rnd();
            vals.push(match r % 4 {
                0 => (f64::from_bits(rnd()), false),
                1 => ((r >> 8) as i32 as f64 / 7.0, false),
                2 => (special[(r >> 8) as usize % special.len()], false),
                _ => ((r >> 8) as u8 as f64, false),
            });
        }
        for desc in [false, true] {
            for &(x, a) in &vals {
                for &(y, b) in &vals {
                    assert_eq!(sort_key(x, a, desc).cmp(&sort_key(y, b, desc)), old(x, a, y, b, desc), "{x} {a} {y} {b} {desc}");
                }
            }
        }
    }
}
