//! String.

use super::*;
use crate::props;

fn this_str(this: Val) -> RF<&'static Str> {
    Ok(unsafe { &*conv::to_str(this)? })
}

/// Clamp a relative index (negative counts from the end) into [0, len].
fn rel(i: f64, len: usize) -> usize {
    let len_f = len as f64;
    let i = if i.is_nan() { 0.0 } else { i.trunc() };
    if i < 0.0 {
        (len_f + i).max(0.0) as usize
    } else {
        i.min(len_f) as usize
    }
}

fn clamp(i: f64, len: usize) -> usize {
    if i.is_nan() || i <= 0.0 {
        0
    } else {
        i.min(len as f64) as usize
    }
}

pub fn find(h: &[u16], n: &[u16], from: usize) -> Option<usize> {
    if n.is_empty() {
        return Some(from.min(h.len()));
    }
    if n.len() > h.len() {
        return None;
    }
    // (most searches are for one character: the rest is only looked at
    // where the first one is)
    let (&first, rest) = n.split_first()?;
    let last = h.len() - n.len();
    let mut at = from;
    while at <= last {
        at += h[at..=last].iter().position(|&c| c == first)?;
        if &h[at + 1..at + n.len()] == rest {
            return Some(at);
        }
        at += 1;
    }
    None
}

fn rfind(h: &[u16], n: &[u16], from: usize) -> Option<usize> {
    if n.len() > h.len() {
        return None;
    }
    let start = from.min(h.len() - n.len());
    (0..=start).rev().find(|&i| &h[i..i + n.len()] == n)
}

fn map_case(s: &Str, upper: bool) -> Vec<u16> {
    let text = String::from_utf16_lossy(&s.chars);
    let r = if upper { text.to_uppercase() } else { text.to_lowercase() };
    r.encode_utf16().collect()
}

fn split(this: Val, a: &[Val]) -> R {
    let s = this_str(this)?;
    let limit = match a.get(1) {
        Some(v) if !v.is_undef() => conv::to_uint32(*v)? as usize,
        _ => u32::MAX as usize,
    };
    let sep = arg(a, 0);
    let mut out = vec![];
    if sep.is_undef() {
        out.push(Val::str(conv::to_str(this)?));
    } else {
        let sep = unsafe { &*conv::to_str(sep)? };
        let h = &s.chars;
        let n = &sep.chars;
        if n.is_empty() {
            for &c in h.iter() {
                out.push(Val::str(vm().new_str16(vec![c])));
            }
        } else {
            let mut start = 0;
            while let Some(i) = find(h, n, start) {
                out.push(Val::str(vm().new_str16(h[start..i].to_vec())));
                start = i + n.len();
            }
            out.push(Val::str(vm().new_str16(h[start..].to_vec())));
        }
    }
    out.truncate(limit);
    Ok(Val::obj(vm().new_array(out)))
}

fn expand_replacement(repl: &[u16], matched: &[u16], before: &[u16], after: &[u16]) -> Vec<u16> {
    let mut out = Vec::with_capacity(repl.len());
    let mut i = 0;
    while i < repl.len() {
        if repl[i] == b'$' as u16 && i + 1 < repl.len() {
            let n = repl[i + 1];
            if n == b'$' as u16 {
                out.push(b'$' as u16);
                i += 2;
                continue;
            } else if n == b'&' as u16 {
                out.extend_from_slice(matched);
                i += 2;
                continue;
            } else if n == b'`' as u16 {
                out.extend_from_slice(before);
                i += 2;
                continue;
            } else if n == b'\'' as u16 {
                out.extend_from_slice(after);
                i += 2;
                continue;
            }
        }
        out.push(repl[i]);
        i += 1;
    }
    out
}

fn replace(this: Val, a: &[Val]) -> R {
    let s = this_str(this)?;
    let pat = arg(a, 0);
    if pat.as_obj().map(|o| o.class().full_name == "RegExp").unwrap_or(false) {
        vm().note_missing("String.replace with RegExp".into());
        return Ok(Val::str(conv::to_str(this)?));
    }
    let p = unsafe { &*conv::to_str(pat)? };
    let h = &s.chars;
    let i = match find(h, &p.chars, 0) {
        Some(i) => i,
        None => return Ok(Val::str(conv::to_str(this)?)),
    };
    let end = i + p.chars.len();
    let r = arg(a, 1);
    let replacement: Vec<u16> = if props::is_callable(r) {
        let m = Val::str(vm().new_str16(h[i..end].to_vec()));
        let res = props::call_value(r, Val::NULL, &[m, Val::int(i as i32), Val::str(conv::to_str(this)?)])?;
        unsafe { (*conv::to_str(res)?).chars.to_vec() }
    } else {
        let rs = unsafe { &*conv::to_str(r)? };
        expand_replacement(&rs.chars, &h[i..end], &h[..i], &h[end..])
    };
    let mut out = h[..i].to_vec();
    out.extend_from_slice(&replacement);
    out.extend_from_slice(&h[end..]);
    ok_str16(out)
}

pub fn substring(s: &Str, from: usize, to: usize) -> R {
    if from == 0 && to == s.len() {
        return Ok(Val::str(s as *const Str as *mut Str));
    }
    ok_str16(s.chars[from..to].to_vec())
}

pub fn install() {
    let vm_ = vm();
    let string = define_class("", "String", vm_.core.object);
    unsafe {
        (*string).builtin = Builtin::String;
        (*string).call_fn = Some(|_, a| {
            if a.is_empty() {
                return Ok(Val::str(vm().names.empty));
            }
            Ok(Val::str(conv::to_str(a[0])?))
        });
    }
    vm_.core.string = string;
    getter(string, "length", |this, _| Ok(Val::int(this_str(this)?.len() as i32)));
    method(string, "toString", |this, _| Ok(Val::str(conv::to_str(this)?)));
    method(string, "valueOf", |this, _| Ok(Val::str(conv::to_str(this)?)));
    method(string, "charAt", |this, a| {
        let s = this_str(this)?;
        let i = arg_num(a, 0, 0.0)?;
        let i = if i.is_nan() { 0.0 } else { i.trunc() };
        if i < 0.0 || i >= s.len() as f64 {
            return Ok(Val::str(vm().names.empty));
        }
        match s.chars.get(i as usize) {
            Some(&c) => Ok(Val::str(vm().intern16(&[c]))),
            None => Ok(Val::str(vm().names.empty)),
        }
    });
    method(string, "charCodeAt", |this, a| {
        let s = this_str(this)?;
        let i = arg_num(a, 0, 0.0)?;
        let i = if i.is_nan() { 0.0 } else { i.trunc() };
        if i < 0.0 || i >= s.len() as f64 {
            return Ok(Val::NAN);
        }
        Ok(Val::int(s.chars[i as usize] as i32))
    });
    method(string, "concat", |this, a| {
        let mut out = this_str(this)?.chars.to_vec();
        for v in a {
            out.extend_from_slice(unsafe { &(*conv::to_str(*v)?).chars });
        }
        ok_str16(out)
    });
    method(string, "indexOf", |this, a| {
        let s = this_str(this)?;
        let n = if a.is_empty() { vm().intern("undefined") } else { conv::to_str(a[0])? };
        let from = clamp(arg_num(a, 1, 0.0)?, s.len());
        Ok(Val::int(find(&s.chars, unsafe { &(*n).chars }, from).map(|i| i as i32).unwrap_or(-1)))
    });
    method(string, "lastIndexOf", |this, a| {
        let s = this_str(this)?;
        let n = if a.is_empty() { vm().intern("undefined") } else { conv::to_str(a[0])? };
        let from = arg_num(a, 1, f64::INFINITY)?;
        let from = if from.is_nan() { s.len() } else { clamp(from, s.len()) };
        Ok(Val::int(rfind(&s.chars, unsafe { &(*n).chars }, from).map(|i| i as i32).unwrap_or(-1)))
    });
    method(string, "slice", |this, a| {
        let s = this_str(this)?;
        let from = rel(arg_num(a, 0, 0.0)?, s.len());
        let to = rel(arg_num(a, 1, f64::INFINITY)?, s.len());
        if from >= to {
            return Ok(Val::str(vm().names.empty));
        }
        substring(s, from, to)
    });
    method(string, "substring", |this, a| {
        let s = this_str(this)?;
        let mut from = clamp(arg_num(a, 0, 0.0)?, s.len());
        let mut to = clamp(arg_num(a, 1, f64::INFINITY)?, s.len());
        if from > to {
            std::mem::swap(&mut from, &mut to);
        }
        substring(s, from, to)
    });
    method(string, "substr", |this, a| {
        let s = this_str(this)?;
        let from = rel(arg_num(a, 0, 0.0)?, s.len());
        let len = arg_num(a, 1, f64::INFINITY)?;
        let len = if len.is_nan() { 0.0 } else { len.trunc() };
        let to = (from as f64 + len.max(0.0)).min(s.len() as f64) as usize;
        if to <= from {
            return Ok(Val::str(vm().names.empty));
        }
        substring(s, from, to)
    });
    method(string, "split", split);
    method(string, "replace", replace);
    method(string, "toLowerCase", |this, _| ok_str16(map_case(this_str(this)?, false)));
    method(string, "toUpperCase", |this, _| ok_str16(map_case(this_str(this)?, true)));
    method(string, "toLocaleLowerCase", |this, _| ok_str16(map_case(this_str(this)?, false)));
    method(string, "toLocaleUpperCase", |this, _| ok_str16(map_case(this_str(this)?, true)));
    method(string, "localeCompare", |this, a| {
        let s = this_str(this)?;
        let o = arg_str(a, 0)?;
        Ok(Val::int(match s.chars.cmp(&o.chars) {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        }))
    });
    method(string, "match", |_, _| {
        vm().note_missing("String.match".into());
        Ok(Val::NULL)
    });
    method(string, "search", |this, a| {
        let s = this_str(this)?;
        let n = arg_str(a, 0)?;
        Ok(Val::int(find(&s.chars, &n.chars, 0).map(|i| i as i32).unwrap_or(-1)))
    });
    smethod(string, "fromCharCode", |_, a| {
        let mut out = Vec::with_capacity(a.len());
        for v in a {
            out.push(conv::to_uint32(*v)? as u16);
        }
        if out.len() == 1 {
            return Ok(Val::str(vm().intern16(&out)));
        }
        ok_str16(out)
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_is_the_plain_search() {
        let plain = |h: &[u16], n: &[u16], from: usize| (from..(h.len() + 1).saturating_sub(n.len())).find(|&i| &h[i..i + n.len()] == n);
        let mut seed = 5u32;
        let mut next = move |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 12) % n
        };
        for _ in 0..20_000 {
            let mut word = |max: u32| (0..next(max)).map(|_| next(3) as u16).collect::<Vec<_>>();
            let (h, n) = (word(12), word(5));
            if n.is_empty() {
                continue;
            }
            for from in 0..=h.len() {
                assert_eq!(find(&h, &n, from), plain(&h, &n, from), "{h:?} {n:?} {from}");
            }
        }
    }
}
