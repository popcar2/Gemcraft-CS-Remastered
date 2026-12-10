//! JSON.parse and JSON.stringify, with AS3's rules (toJSON, replacer
//! function or key list, indentation, class instances by their public
//! properties).

use super::*;
use crate::errors::{throw_error, ErrKind};
use crate::props;

// ------------------------------------------------------------------ parse

struct Parser<'a> {
    s: &'a [u16],
    i: usize,
}

fn syntax() -> Thrown {
    throw_error(ErrKind::Syntax, "Error #1132: Invalid JSON parse input.")
}

impl<'a> Parser<'a> {
    fn ws(&mut self) {
        while let Some(&c) = self.s.get(self.i) {
            if c == b' ' as u16 || c == b'\t' as u16 || c == b'\n' as u16 || c == b'\r' as u16 {
                self.i += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<u16> {
        self.s.get(self.i).copied()
    }

    fn eat(&mut self, c: u8) -> RF<()> {
        if self.peek() == Some(c as u16) {
            self.i += 1;
            Ok(())
        } else {
            Err(syntax())
        }
    }

    fn lit(&mut self, word: &str, v: Val) -> RF<Val> {
        for b in word.bytes() {
            self.eat(b)?;
        }
        Ok(v)
    }

    fn value(&mut self) -> RF<Val> {
        self.ws();
        match self.peek().ok_or_else(syntax)? {
            0x7B => self.object(),
            0x5B => self.array(),
            0x22 => Ok(Val::str(self.string()?)),
            0x74 => self.lit("true", Val::TRUE),
            0x66 => self.lit("false", Val::FALSE),
            0x6E => self.lit("null", Val::NULL),
            c if c == b'-' as u16 || (b'0' as u16..=b'9' as u16).contains(&c) => self.number(),
            _ => Err(syntax()),
        }
    }

    fn number(&mut self) -> RF<Val> {
        let start = self.i;
        let digit = |c: Option<u16>| matches!(c, Some(x) if (b'0' as u16..=b'9' as u16).contains(&x));
        if self.peek() == Some(b'-' as u16) {
            self.i += 1;
        }
        if !digit(self.peek()) {
            return Err(syntax());
        }
        if self.peek() == Some(b'0' as u16) {
            self.i += 1;
        } else {
            while digit(self.peek()) {
                self.i += 1;
            }
        }
        if self.peek() == Some(b'.' as u16) {
            self.i += 1;
            if !digit(self.peek()) {
                return Err(syntax());
            }
            while digit(self.peek()) {
                self.i += 1;
            }
        }
        if matches!(self.peek(), Some(c) if c == b'e' as u16 || c == b'E' as u16) {
            self.i += 1;
            if matches!(self.peek(), Some(c) if c == b'+' as u16 || c == b'-' as u16) {
                self.i += 1;
            }
            if !digit(self.peek()) {
                return Err(syntax());
            }
            while digit(self.peek()) {
                self.i += 1;
            }
        }
        Ok(Val::num(conv::str_to_number(&self.s[start..self.i])))
    }

    fn string(&mut self) -> RF<*mut Str> {
        self.eat(b'"')?;
        let mut out: Vec<u16> = Vec::new();
        loop {
            let c = self.peek().ok_or_else(syntax)?;
            self.i += 1;
            match c {
                0x22 => break,
                0x5C => {
                    let e = self.peek().ok_or_else(syntax)?;
                    self.i += 1;
                    out.push(match e as u8 {
                        b'"' => b'"' as u16,
                        b'\\' => b'\\' as u16,
                        b'/' => b'/' as u16,
                        b'b' => 8,
                        b'f' => 12,
                        b'n' => 10,
                        b'r' => 13,
                        b't' => 9,
                        b'u' => {
                            let h = self.s.get(self.i..self.i + 4).ok_or_else(syntax)?;
                            let hs = String::from_utf16_lossy(h);
                            self.i += 4;
                            u16::from_str_radix(&hs, 16).map_err(|_| syntax())?
                        }
                        _ => return Err(syntax()),
                    });
                }
                c if c < 0x20 => return Err(syntax()),
                c => out.push(c),
            }
        }
        Ok(vm().new_str16(out))
    }

    fn array(&mut self) -> RF<Val> {
        self.eat(b'[')?;
        let mut items = Vec::new();
        self.ws();
        if self.peek() == Some(b']' as u16) {
            self.i += 1;
            return Ok(Val::obj(vm().new_array(items)));
        }
        loop {
            items.push(self.value()?);
            self.ws();
            match self.peek() {
                Some(0x2C) => self.i += 1,
                Some(0x5D) => {
                    self.i += 1;
                    break;
                }
                _ => return Err(syntax()),
            }
        }
        Ok(Val::obj(vm().new_array(items)))
    }

    fn object(&mut self) -> RF<Val> {
        self.eat(b'{')?;
        let o = vm().new_object();
        self.ws();
        if self.peek() == Some(b'}' as u16) {
            self.i += 1;
            return Ok(Val::obj(o));
        }
        loop {
            self.ws();
            let k = self.string()?;
            self.ws();
            self.eat(b':')?;
            let v = self.value()?;
            let key = vm().intern_ptr(k);
            props::set_rt(Val::obj(o), &NsSpec::One(NS_PUBLIC), Val::str(key), v, false)?;
            self.ws();
            match self.peek() {
                Some(0x2C) => self.i += 1,
                Some(0x7D) => {
                    self.i += 1;
                    break;
                }
                _ => return Err(syntax()),
            }
        }
        Ok(Val::obj(o))
    }
}

fn revive(holder: Val, key: Val, reviver: Val) -> R {
    let v = props::get_rt(holder, &NsSpec::One(NS_PUBLIC), key)?;
    if let Some(o) = v.as_obj() {
        match &o.kind {
            ObjKind::Array(items) => {
                for i in 0..items.len() {
                    let k = Val::int(i as i32);
                    let nv = revive(v, k, reviver)?;
                    if let ObjKind::Array(items) = &mut o.kind {
                        items[i] = nv;
                    }
                }
            }
            _ => {
                let keys: Vec<*mut Str> = o.dynp.as_ref().map(|d| d.keys.clone()).unwrap_or_default();
                for k in keys {
                    let nv = revive(v, Val::str(k), reviver)?;
                    if nv.is_undef() {
                        props::delete_named(v, k)?;
                    } else {
                        o.set_dyn(k, nv);
                    }
                }
            }
        }
    }
    let ks = conv::coerce_str(key)?;
    props::call_value(reviver, holder, &[ks, v])
}

fn parse(_: Val, a: &[Val]) -> R {
    let text = arg(a, 0);
    if text.is_nullish() {
        return Err(syntax());
    }
    let s = unsafe { &*conv::to_str(text)? };
    let mut p = Parser { s: &s.chars, i: 0 };
    let v = p.value()?;
    p.ws();
    if p.i != s.chars.len() {
        return Err(syntax());
    }
    let reviver = arg(a, 1);
    if props::is_callable(reviver) {
        let root = vm().new_object();
        let k = vm().intern("");
        unsafe { (*root).set_dyn(k, v) };
        return revive(Val::obj(root), Val::str(k), reviver);
    }
    Ok(v)
}

// ------------------------------------------------------------------ stringify

struct Out {
    buf: Vec<u16>,
    gap: Vec<u16>,
    indent: Vec<u16>,
    replacer: Val,
    keys: Option<Vec<*mut Str>>,
    stack: Vec<*mut Obj>,
}

fn quote(out: &mut Vec<u16>, s: &[u16]) {
    out.push(b'"' as u16);
    for &c in s {
        match c {
            0x22 => out.extend_from_slice(&[b'\\' as u16, b'"' as u16]),
            0x5C => out.extend_from_slice(&[b'\\' as u16, b'\\' as u16]),
            8 => out.extend_from_slice(&[b'\\' as u16, b'b' as u16]),
            12 => out.extend_from_slice(&[b'\\' as u16, b'f' as u16]),
            10 => out.extend_from_slice(&[b'\\' as u16, b'n' as u16]),
            13 => out.extend_from_slice(&[b'\\' as u16, b'r' as u16]),
            9 => out.extend_from_slice(&[b'\\' as u16, b't' as u16]),
            c if c < 0x20 => out.extend(format!("\\u{:04x}", c).encode_utf16()),
            c => out.push(c),
        }
    }
    out.push(b'"' as u16);
}

/// Public properties of a value, in the order JSON writes them.
fn own_keys(o: &Obj) -> Vec<*mut Str> {
    let mut keys = Vec::new();
    if o.class().abc_index.is_some() || o.class().sealed {
        // class instance: public vars and getters, by name for a stable order
        let mut named: Vec<(String, *mut Str)> = o
            .class()
            .itraits
            .by_name
            .iter()
            .filter(|(_, v)| {
                v.iter().any(|(ns, b)| {
                    *ns == NS_PUBLIC && matches!(b, Binding::Slot { .. } | Binding::Accessor { get: Some(_), .. })
                })
            })
            .map(|(k, _)| (unsafe { (**k).to_string_lossy() }, *k))
            .collect();
        named.sort();
        keys.extend(named.into_iter().map(|(_, k)| k));
    }
    if let Some(d) = &o.dynp {
        keys.extend(d.keys.iter().copied());
    }
    keys
}

impl Out {
    fn newline(&mut self) {
        if !self.gap.is_empty() {
            self.buf.push(b'\n' as u16);
            self.buf.extend_from_slice(&self.indent.clone());
        }
    }

    /// Write one value; returns false when it is skipped (undefined, function).
    fn value(&mut self, holder: Val, key: Val, mut v: Val) -> RF<bool> {
        if v.is_obj() {
            let tj = vm().intern("toJSON");
            if props::has_property(v, tj) {
                let f = props::get_public(v, tj)?;
                if props::is_callable(f) {
                    v = props::call_value(f, v, &[conv::coerce_str(key)?])?;
                }
            }
        }
        if props::is_callable(self.replacer) {
            v = props::call_value(self.replacer, holder, &[conv::coerce_str(key)?, v])?;
        }
        match v.view() {
            crate::gc::V::Undef => return Ok(false),
            crate::gc::V::Null => self.buf.extend("null".encode_utf16()),
            crate::gc::V::Bool(b) => self.buf.extend(if b { "true" } else { "false" }.encode_utf16()),
            crate::gc::V::Int(i) => self.buf.extend(i.to_string().encode_utf16()),
            crate::gc::V::Num(d) => {
                let s = if d.is_finite() { conv::number_to_string(d) } else { "null".into() };
                self.buf.extend(s.encode_utf16());
            }
            crate::gc::V::Str(s) => quote(&mut self.buf, &s.chars),
            crate::gc::V::Obj(o) => {
                if props::is_callable(v) {
                    return Ok(false);
                }
                let p = o as *const Obj as *mut Obj;
                if self.stack.contains(&p) {
                    return Err(throw_error(ErrKind::Type, "Error #1129: Cyclic structure cannot be converted to JSON string."));
                }
                self.stack.push(p);
                let r = match &o.kind {
                    ObjKind::Array(items) => self.list(v, items.clone()),
                    ObjKind::Vector(x) => self.list(v, x.items.clone()),
                    _ => match o.kind {
                        ObjKind::Class(_) | ObjKind::Function(_) => Ok(()),
                        _ => self.object(v, o),
                    },
                };
                self.stack.pop();
                r?;
            }
        }
        Ok(true)
    }

    fn list(&mut self, holder: Val, items: Vec<Val>) -> RF<()> {
        self.buf.push(b'[' as u16);
        let outer = self.indent.clone();
        self.indent.extend_from_slice(&self.gap.clone());
        for (i, x) in items.iter().enumerate() {
            if i > 0 {
                self.buf.push(b',' as u16);
            }
            self.newline();
            if !self.value(holder, Val::int(i as i32), *x)? {
                self.buf.extend("null".encode_utf16());
            }
        }
        self.indent = outer;
        if !items.is_empty() {
            self.newline();
        }
        self.buf.push(b']' as u16);
        Ok(())
    }

    fn object(&mut self, holder: Val, o: &Obj) -> RF<()> {
        self.buf.push(b'{' as u16);
        let outer = self.indent.clone();
        self.indent.extend_from_slice(&self.gap.clone());
        let keys = match &self.keys {
            Some(k) => k.clone(),
            None => own_keys(o),
        };
        let mut first = true;
        for k in keys {
            let v = props::get_rt(holder, &NsSpec::One(NS_PUBLIC), Val::str(k))?;
            let mark = self.buf.len();
            if !first {
                self.buf.push(b',' as u16);
            }
            self.newline();
            quote(&mut self.buf, unsafe { &(*k).chars });
            self.buf.push(b':' as u16);
            if !self.gap.is_empty() {
                self.buf.push(b' ' as u16);
            }
            if self.value(holder, Val::str(k), v)? {
                first = false;
            } else {
                self.buf.truncate(mark);
            }
        }
        self.indent = outer;
        if !first {
            self.newline();
        }
        self.buf.push(b'}' as u16);
        Ok(())
    }
}

fn stringify(_: Val, a: &[Val]) -> R {
    let replacer = arg(a, 1);
    let keys = match replacer.as_obj().map(|o| &o.kind) {
        Some(ObjKind::Array(items)) => {
            let mut k = Vec::new();
            for x in items.clone() {
                if x.is_str() || x.is_number() {
                    k.push(vm().intern_ptr(conv::to_str(x)?));
                }
            }
            Some(k)
        }
        _ => None,
    };
    let space = arg(a, 2);
    let gap: Vec<u16> = if space.is_number() {
        let n = conv::to_int32(space)?.clamp(0, 10) as usize;
        vec![b' ' as u16; n]
    } else if space.is_str() {
        unsafe { (*space.str_ptr()).chars.iter().take(10).copied().collect() }
    } else {
        Vec::new()
    };
    let mut out = Out { buf: Vec::new(), gap, indent: Vec::new(), replacer, keys, stack: Vec::new() };
    let root = vm().new_object();
    let k = vm().names.empty;
    if !out.value(Val::obj(root), Val::str(k), arg(a, 0))? {
        return Ok(Val::UNDEF);
    }
    Ok(Val::str(vm().new_str16(out.buf)))
}

pub fn install() {
    let j = define_class("", "JSON", vm().core.object);
    smethod(j, "parse", parse);
    smethod(j, "stringify", stringify);
}
