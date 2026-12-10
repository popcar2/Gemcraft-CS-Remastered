//! flash.filters: the filter value classes. Fields are slots in constructor
//! argument order; the rasterizer reads them by index.

use super::*;

#[derive(Clone, Copy)]
enum D {
    Num(f64),
    Uint(u32),
    Int(i32),
    Bool(bool),
    Str(&'static str),
    Array,
}

const BLUR: &[(&str, D)] = &[("blurX", D::Num(4.0)), ("blurY", D::Num(4.0)), ("quality", D::Int(1))];
const GLOW: &[(&str, D)] = &[
    ("color", D::Uint(0xFF0000)),
    ("alpha", D::Num(1.0)),
    ("blurX", D::Num(6.0)),
    ("blurY", D::Num(6.0)),
    ("strength", D::Num(2.0)),
    ("quality", D::Int(1)),
    ("inner", D::Bool(false)),
    ("knockout", D::Bool(false)),
];
const DROP: &[(&str, D)] = &[
    ("distance", D::Num(4.0)),
    ("angle", D::Num(45.0)),
    ("color", D::Uint(0)),
    ("alpha", D::Num(1.0)),
    ("blurX", D::Num(4.0)),
    ("blurY", D::Num(4.0)),
    ("strength", D::Num(1.0)),
    ("quality", D::Int(1)),
    ("inner", D::Bool(false)),
    ("knockout", D::Bool(false)),
    ("hideObject", D::Bool(false)),
];
const BEVEL: &[(&str, D)] = &[
    ("distance", D::Num(4.0)),
    ("angle", D::Num(45.0)),
    ("highlightColor", D::Uint(0xFFFFFF)),
    ("highlightAlpha", D::Num(1.0)),
    ("shadowColor", D::Uint(0)),
    ("shadowAlpha", D::Num(1.0)),
    ("blurX", D::Num(4.0)),
    ("blurY", D::Num(4.0)),
    ("strength", D::Num(1.0)),
    ("quality", D::Int(1)),
    ("type", D::Str("inner")),
    ("knockout", D::Bool(false)),
];
const MATRIX: &[(&str, D)] = &[("matrix", D::Array)];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Blur,
    Glow,
    DropShadow,
    Bevel,
    ColorMatrix,
}

struct FilterClasses {
    list: Vec<(*mut ClassRt, Kind)>,
}

static mut FC: FilterClasses = FilterClasses { list: Vec::new() };

fn fc() -> &'static FilterClasses {
    unsafe { &*std::ptr::addr_of!(FC) }
}

fn spec(k: Kind) -> &'static [(&'static str, D)] {
    match k {
        Kind::Blur => BLUR,
        Kind::Glow => GLOW,
        Kind::DropShadow => DROP,
        Kind::Bevel => BEVEL,
        Kind::ColorMatrix => MATRIX,
    }
}

/// The filter kind of an object, if it is one of the built-in filters.
pub fn kind_of(v: Val) -> Option<Kind> {
    let o = v.as_obj()?;
    fc().list.iter().find(|(c, _)| o.class().is_subclass_of(*c)).map(|(_, k)| *k)
}

fn class_of(k: Kind) -> *mut ClassRt {
    fc().list.iter().find(|(_, x)| *x == k).map(|(c, _)| *c).unwrap()
}

fn identity_matrix() -> Val {
    let mut m = vec![Val::num(0.0); 20];
    for i in [0, 6, 12, 18] {
        m[i] = Val::num(1.0);
    }
    Val::obj(vm().new_array(m))
}

fn copy_array(v: Val) -> RF<Val> {
    match v.as_obj().map(|o| &o.kind) {
        Some(ObjKind::Array(items)) => {
            let nums: Vec<Val> = items.iter().map(|x| conv::to_number(*x).map(Val::num)).collect::<RF<_>>()?;
            Ok(Val::obj(vm().new_array(nums)))
        }
        _ => Ok(identity_matrix()),
    }
}

fn default_val(d: D) -> Val {
    match d {
        D::Num(x) => Val::num(x),
        D::Uint(x) => Val::uint(x),
        D::Int(x) => Val::int(x),
        D::Bool(b) => Val::bool(b),
        D::Str(s) => str_val(s),
        D::Array => Val::NULL,
    }
}

fn kind_code(d: D) -> u8 {
    match d {
        D::Num(_) => abi::K_NUMBER,
        D::Uint(_) => abi::K_UINT,
        D::Int(_) => abi::K_INT,
        D::Bool(_) => abi::K_BOOLEAN,
        D::Str(_) => abi::K_STRING,
        D::Array => abi::K_ANY,
    }
}

fn ctor(t: Val, a: &[Val]) -> R {
    let k = kind_of(t).unwrap();
    let o = this_obj(t)?;
    for (i, (_, d)) in spec(k).iter().enumerate() {
        let v = match a.get(i) {
            Some(v) if !matches!(d, D::Array) => conv::coerce_kind(*v, kind_code(*d))?,
            Some(v) => copy_array(*v)?,
            None if matches!(d, D::Array) => identity_matrix(),
            None => default_val(*d),
        };
        o.slots[i] = v;
    }
    Ok(Val::UNDEF)
}

fn clone_filter(t: Val) -> R {
    let k = kind_of(t).ok_or_else(|| throw_error(ErrKind::Type, "Error #1034: not a filter"))?;
    let o = this_obj(t)?;
    let n = new_obj(o.class);
    for (i, (_, d)) in spec(k).iter().enumerate() {
        n.slots[i] = if matches!(d, D::Array) { copy_array(o.slots[i])? } else { o.slots[i] };
    }
    Ok(Val::obj(n))
}

/// Copies of a list of filters (display objects keep their own copies).
pub fn clone_all(list: &[Val]) -> RF<Vec<Val>> {
    let mut out = Vec::with_capacity(list.len());
    for &f in list {
        if f.is_nullish() {
            continue;
        }
        if kind_of(f).is_some() {
            out.push(clone_filter(f)?);
        } else {
            out.push(crate::props::call_public(f, "clone", &[])?);
        }
    }
    Ok(out)
}

fn make(k: Kind, vals: &[Val]) -> Val {
    let o = new_obj(class_of(k));
    for (i, v) in vals.iter().enumerate() {
        o.slots[i] = *v;
    }
    Val::obj(o)
}

fn color(c: &swf::Color) -> Val {
    Val::uint(((c.r as u32) << 16) | ((c.g as u32) << 8) | c.b as u32)
}

fn alpha(c: &swf::Color) -> Val {
    Val::num(c.a as f64 / 255.0)
}

/// Filter objects for filters placed on the timeline.
pub fn from_swf(list: &[swf::Filter]) -> Vec<Val> {
    let n = |x: f64| Val::num(x);
    let mut out = Vec::new();
    for f in list {
        let v = match f {
            swf::Filter::BlurFilter(b) => {
                make(Kind::Blur, &[n(b.blur_x.to_f64()), n(b.blur_y.to_f64()), Val::int(b.num_passes() as i32)])
            }
            swf::Filter::GlowFilter(g) => make(
                Kind::Glow,
                &[
                    color(&g.color),
                    alpha(&g.color),
                    n(g.blur_x.to_f64()),
                    n(g.blur_y.to_f64()),
                    n(g.strength.to_f64()),
                    Val::int(g.num_passes() as i32),
                    Val::bool(g.is_inner()),
                    Val::bool(g.is_knockout()),
                ],
            ),
            swf::Filter::DropShadowFilter(d) => make(
                Kind::DropShadow,
                &[
                    n(d.distance.to_f64()),
                    n(d.angle.to_f64().to_degrees()),
                    color(&d.color),
                    alpha(&d.color),
                    n(d.blur_x.to_f64()),
                    n(d.blur_y.to_f64()),
                    n(d.strength.to_f64()),
                    Val::int(d.num_passes() as i32),
                    Val::bool(d.is_inner()),
                    Val::bool(d.is_knockout()),
                    Val::bool(d.hide_object()),
                ],
            ),
            swf::Filter::BevelFilter(b) => make(
                Kind::Bevel,
                &[
                    n(b.distance.to_f64()),
                    n(b.angle.to_f64().to_degrees()),
                    color(&b.highlight_color),
                    alpha(&b.highlight_color),
                    color(&b.shadow_color),
                    alpha(&b.shadow_color),
                    n(b.blur_x.to_f64()),
                    n(b.blur_y.to_f64()),
                    n(b.strength.to_f64()),
                    Val::int(b.num_passes() as i32),
                    str_val(if b.is_on_top() { "full" } else if b.is_inner() { "inner" } else { "outer" }),
                    Val::bool(b.is_knockout()),
                ],
            ),
            swf::Filter::ColorMatrixFilter(m) => {
                let items: Vec<Val> = m.matrix.iter().map(|x| Val::num(*x as f64)).collect();
                make(Kind::ColorMatrix, &[Val::obj(vm().new_array(items))])
            }
            _ => {
                not_implemented("timeline gradient/convolution filters");
                continue;
            }
        };
        out.push(v);
    }
    out
}

pub fn install(_c: &mut Classes) {
    let base = define_class("flash.filters", "BitmapFilter", vm().core.object);
    method(base, "clone", |t, _| clone_filter(t));
    let mut list = Vec::new();
    for (name, k) in [
        ("BlurFilter", Kind::Blur),
        ("GlowFilter", Kind::Glow),
        ("DropShadowFilter", Kind::DropShadow),
        ("BevelFilter", Kind::Bevel),
        ("ColorMatrixFilter", Kind::ColorMatrix),
    ] {
        let c = define_class("flash.filters", name, base);
        for (f, d) in spec(k) {
            field(c, f, default_val(*d), kind_code(*d));
        }
        unsafe { (*c).native_ctor = Some(ctor) };
        method(c, "clone", |t, _| clone_filter(t));
        list.push((c, k));
    }
    unsafe { (*std::ptr::addr_of_mut!(FC)).list = list };
    let q = define_class("flash.filters", "BitmapFilterQuality", vm().core.object);
    for (n, v) in [("LOW", 1), ("MEDIUM", 2), ("HIGH", 3)] {
        sconst_int(q, n, v);
    }
    enum_class("flash.filters", "BitmapFilterType", &[("FULL", "full"), ("INNER", "inner"), ("OUTER", "outer")]);
}
