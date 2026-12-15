//! flash.geom: Point, Rectangle, Matrix, ColorTransform, Transform.

use super::*;
use crate::conv::number_to_string as nstr;
use crate::native_any;

// slot layouts
pub const PX: u32 = 0;
pub const PY: u32 = 1;
pub const RX: u32 = 0;
pub const RY: u32 = 1;
pub const RW: u32 = 2;
pub const RH: u32 = 3;

// ------------------------------------------------------------------ Rust types

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mat {
    pub a: f64,
    pub b: f64,
    pub c: f64,
    pub d: f64,
    pub tx: f64,
    pub ty: f64,
}

impl Default for Mat {
    fn default() -> Self {
        Mat::IDENTITY
    }
}

impl Mat {
    pub const IDENTITY: Mat = Mat { a: 1.0, b: 0.0, c: 0.0, d: 1.0, tx: 0.0, ty: 0.0 };

    /// `self` applied after `inner` (as Matrix.concat: inner.concat(self)).
    pub fn mul(&self, inner: &Mat) -> Mat {
        Mat {
            a: inner.a * self.a + inner.b * self.c,
            b: inner.a * self.b + inner.b * self.d,
            c: inner.c * self.a + inner.d * self.c,
            d: inner.c * self.b + inner.d * self.d,
            tx: inner.tx * self.a + inner.ty * self.c + self.tx,
            ty: inner.tx * self.b + inner.ty * self.d + self.ty,
        }
    }

    pub fn apply(&self, x: f64, y: f64) -> (f64, f64) {
        (self.a * x + self.c * y + self.tx, self.b * x + self.d * y + self.ty)
    }

    pub fn invert(&self) -> Mat {
        let det = self.a * self.d - self.b * self.c;
        if det == 0.0 {
            // Flash: a singular matrix inverts to a pure translation reset
            return Mat { a: 1.0, b: 0.0, c: 0.0, d: 1.0, tx: -self.tx, ty: -self.ty };
        }
        let a = self.d / det;
        let b = -self.b / det;
        let c = -self.c / det;
        let d = self.a / det;
        Mat { a, b, c, d, tx: -(a * self.tx + c * self.ty), ty: -(b * self.tx + d * self.ty) }
    }

    pub fn from_swf(m: &swf::Matrix) -> Mat {
        Mat {
            a: m.a.to_f64(),
            b: m.b.to_f64(),
            c: m.c.to_f64(),
            d: m.d.to_f64(),
            tx: m.tx.to_pixels(),
            ty: m.ty.to_pixels(),
        }
    }

    /// Bounding box of a transformed rectangle.
    pub fn transform_rect(&self, r: &Rect) -> Rect {
        if r.is_empty_bounds() {
            return Rect::EMPTY;
        }
        let pts = [
            self.apply(r.x0, r.y0),
            self.apply(r.x1, r.y0),
            self.apply(r.x0, r.y1),
            self.apply(r.x1, r.y1),
        ];
        let mut o = Rect::EMPTY;
        for (x, y) in pts {
            o.include(x, y);
        }
        o
    }
}

/// Axis-aligned bounds as min/max corners; "empty" has x0 > x1.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

impl Default for Rect {
    fn default() -> Self {
        Rect::EMPTY
    }
}

impl Rect {
    pub const EMPTY: Rect = Rect { x0: f64::INFINITY, y0: f64::INFINITY, x1: f64::NEG_INFINITY, y1: f64::NEG_INFINITY };

    pub fn xywh(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect { x0: x, y0: y, x1: x + w, y1: y + h }
    }
    pub fn is_empty_bounds(&self) -> bool {
        !(self.x0 <= self.x1 && self.y0 <= self.y1)
    }
    pub fn include(&mut self, x: f64, y: f64) {
        self.x0 = self.x0.min(x);
        self.y0 = self.y0.min(y);
        self.x1 = self.x1.max(x);
        self.y1 = self.y1.max(y);
    }
    pub fn union(&mut self, o: &Rect) {
        if o.is_empty_bounds() {
            return;
        }
        if self.is_empty_bounds() {
            *self = *o;
            return;
        }
        self.include(o.x0, o.y0);
        self.include(o.x1, o.y1);
    }
    pub fn w(&self) -> f64 {
        if self.is_empty_bounds() {
            0.0
        } else {
            self.x1 - self.x0
        }
    }
    pub fn h(&self) -> f64 {
        if self.is_empty_bounds() {
            0.0
        } else {
            self.y1 - self.y0
        }
    }
    pub fn from_swf(r: &swf::Rectangle<swf::Twips>) -> Rect {
        Rect { x0: r.x_min.to_pixels(), y0: r.y_min.to_pixels(), x1: r.x_max.to_pixels(), y1: r.y_max.to_pixels() }
    }
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }
}

/// Color transform: multipliers then offsets, per channel (r, g, b, a).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CxForm {
    pub mul: [f64; 4],
    pub add: [f64; 4],
}

impl Default for CxForm {
    fn default() -> Self {
        CxForm::IDENTITY
    }
}

impl CxForm {
    pub const IDENTITY: CxForm = CxForm { mul: [1.0; 4], add: [0.0; 4] };

    /// `self` applied after `inner`.
    pub fn mul(&self, inner: &CxForm) -> CxForm {
        let mut o = CxForm::IDENTITY;
        for i in 0..4 {
            o.mul[i] = inner.mul[i] * self.mul[i];
            o.add[i] = inner.add[i] * self.mul[i] + self.add[i];
        }
        o
    }

    pub fn from_swf(c: &swf::ColorTransform) -> CxForm {
        CxForm {
            mul: [c.r_multiply.to_f64(), c.g_multiply.to_f64(), c.b_multiply.to_f64(), c.a_multiply.to_f64()],
            add: [c.r_add as f64, c.g_add as f64, c.b_add as f64, c.a_add as f64],
        }
    }

    pub fn is_identity(&self) -> bool {
        *self == CxForm::IDENTITY
    }
}

// ------------------------------------------------------------------ values <-> objects

pub fn new_point(x: f64, y: f64) -> Val {
    let o = new_obj(cls().point);
    set_snum(o, PX, x);
    set_snum(o, PY, y);
    Val::obj(o)
}

pub fn new_rect(x: f64, y: f64, w: f64, h: f64) -> Val {
    let o = new_obj(cls().rectangle);
    set_snum(o, RX, x);
    set_snum(o, RY, y);
    set_snum(o, RW, w);
    set_snum(o, RH, h);
    Val::obj(o)
}

/// Rectangle object for bounds (empty bounds become 0,0,0,0).
pub fn rect_val(r: &Rect) -> Val {
    if r.is_empty_bounds() {
        new_rect(0.0, 0.0, 0.0, 0.0)
    } else {
        new_rect(r.x0, r.y0, r.w(), r.h())
    }
}

pub fn new_matrix(m: &Mat) -> Val {
    let o = new_obj(cls().matrix);
    for (i, v) in [m.a, m.b, m.c, m.d, m.tx, m.ty].into_iter().enumerate() {
        set_snum(o, i as u32, v);
    }
    Val::obj(o)
}

pub fn new_cxform(c: &CxForm) -> Val {
    let o = new_obj(cls().color_transform);
    for i in 0..4 {
        set_snum(o, i as u32, c.mul[i]);
        set_snum(o, i as u32 + 4, c.add[i]);
    }
    Val::obj(o)
}

fn typed(v: Val, c: *mut ClassRt, what: &str) -> RF<Option<&'static mut Obj>> {
    if v.is_nullish() {
        return Ok(None);
    }
    // (mostly the class itself)
    if let Some(o) = v.as_obj().filter(|o| o.class == c) {
        return Ok(Some(o));
    }
    if !crate::props::is_type(v, c) {
        return Err(throw_error(ErrKind::Type, &format!("Error #1034: Type Coercion failed: cannot convert value to {what}.")));
    }
    Ok(v.as_obj())
}

pub fn point_of(v: Val) -> RF<Option<(f64, f64)>> {
    Ok(typed(v, cls().point, "flash.geom.Point")?.map(|o| (snum(o, PX), snum(o, PY))))
}

/// Rectangle as (x, y, width, height).
pub fn rect_of(v: Val) -> RF<Option<(f64, f64, f64, f64)>> {
    Ok(typed(v, cls().rectangle, "flash.geom.Rectangle")?.map(|o| (snum(o, RX), snum(o, RY), snum(o, RW), snum(o, RH))))
}

pub fn matrix_of(v: Val) -> RF<Option<Mat>> {
    Ok(typed(v, cls().matrix, "flash.geom.Matrix")?.map(|o| Mat {
        a: snum(o, 0),
        b: snum(o, 1),
        c: snum(o, 2),
        d: snum(o, 3),
        tx: snum(o, 4),
        ty: snum(o, 5),
    }))
}

pub fn cxform_of(v: Val) -> RF<Option<CxForm>> {
    Ok(typed(v, cls().color_transform, "flash.geom.ColorTransform")?.map(|o| {
        let mut c = CxForm::IDENTITY;
        for i in 0..4 {
            c.mul[i] = snum(o, i as u32);
            c.add[i] = snum(o, i as u32 + 4);
        }
        c
    }))
}

fn set_matrix_slots(o: &mut Obj, m: &Mat) {
    for (i, v) in [m.a, m.b, m.c, m.d, m.tx, m.ty].into_iter().enumerate() {
        set_snum(o, i as u32, v);
    }
}

fn this_matrix(this: Val) -> RF<(&'static mut Obj, Mat)> {
    let o = this_obj(this)?;
    let m = Mat { a: snum(o, 0), b: snum(o, 1), c: snum(o, 2), d: snum(o, 3), tx: snum(o, 4), ty: snum(o, 5) };
    Ok((o, m))
}

fn nums<const N: usize>(a: &[Val], defaults: &[f64; N]) -> RF<[f64; N]> {
    let mut out = *defaults;
    for (i, d) in defaults.iter().enumerate() {
        out[i] = arg_num(a, i, *d)?;
    }
    Ok(out)
}

// ------------------------------------------------------------------ Point

fn install_point(c: &mut Classes) {
    let p = define_class("flash.geom", "Point", vm().core.object);
    c.point = p;
    field(p, "x", Val::num(0.0), abi::K_NUMBER);
    field(p, "y", Val::num(0.0), abi::K_NUMBER);
    unsafe {
        (*p).native_ctor = Some(|t, a| {
            let o = this_obj(t)?;
            set_snum(o, PX, arg_num(a, 0, 0.0)?);
            set_snum(o, PY, arg_num(a, 1, 0.0)?);
            Ok(Val::UNDEF)
        })
    };
    getter(p, "length", |t, _| {
        let o = this_obj(t)?;
        Ok(Val::num(libm::hypot(snum(o, PX), snum(o, PY))))
    });
    method(p, "clone", |t, _| {
        let o = this_obj(t)?;
        Ok(new_point(snum(o, PX), snum(o, PY)))
    });
    method(p, "add", |t, a| {
        let o = this_obj(t)?;
        let (x, y) = point_of(arg(a, 0))?.ok_or_else(|| null_arg("v"))?;
        Ok(new_point(snum(o, PX) + x, snum(o, PY) + y))
    });
    method(p, "subtract", |t, a| {
        let o = this_obj(t)?;
        let (x, y) = point_of(arg(a, 0))?.ok_or_else(|| null_arg("v"))?;
        Ok(new_point(snum(o, PX) - x, snum(o, PY) - y))
    });
    method(p, "equals", |t, a| {
        let o = this_obj(t)?;
        Ok(Val::bool(point_of(arg(a, 0))? == Some((snum(o, PX), snum(o, PY)))))
    });
    method(p, "offset", |t, a| {
        let o = this_obj(t)?;
        let (dx, dy) = (arg_num(a, 0, 0.0)?, arg_num(a, 1, 0.0)?);
        set_snum(o, PX, snum(o, PX) + dx);
        set_snum(o, PY, snum(o, PY) + dy);
        Ok(Val::UNDEF)
    });
    method(p, "normalize", |t, a| {
        let o = this_obj(t)?;
        let len = arg_num(a, 0, 0.0)?;
        let (x, y) = (snum(o, PX), snum(o, PY));
        let cur = libm::hypot(x, y);
        if cur > 0.0 {
            set_snum(o, PX, x * len / cur);
            set_snum(o, PY, y * len / cur);
        }
        Ok(Val::UNDEF)
    });
    method(p, "setTo", |t, a| {
        let o = this_obj(t)?;
        set_snum(o, PX, arg_num(a, 0, 0.0)?);
        set_snum(o, PY, arg_num(a, 1, 0.0)?);
        Ok(Val::UNDEF)
    });
    method(p, "copyFrom", |t, a| {
        let o = this_obj(t)?;
        let (x, y) = point_of(arg(a, 0))?.ok_or_else(|| null_arg("sourcePoint"))?;
        set_snum(o, PX, x);
        set_snum(o, PY, y);
        Ok(Val::UNDEF)
    });
    method(p, "toString", |t, _| {
        let o = this_obj(t)?;
        ok_str(&format!("(x={}, y={})", nstr(snum(o, PX)), nstr(snum(o, PY))))
    });
    smethod(p, "distance", |_, a| {
        let (x1, y1) = point_of(arg(a, 0))?.ok_or_else(|| null_arg("pt1"))?;
        let (x2, y2) = point_of(arg(a, 1))?.ok_or_else(|| null_arg("pt2"))?;
        Ok(Val::num(libm::hypot(x2 - x1, y2 - y1)))
    });
    smethod(p, "interpolate", |_, a| {
        let (x1, y1) = point_of(arg(a, 0))?.ok_or_else(|| null_arg("pt1"))?;
        let (x2, y2) = point_of(arg(a, 1))?.ok_or_else(|| null_arg("pt2"))?;
        let f = arg_num(a, 2, 0.0)?;
        Ok(new_point(x2 + f * (x1 - x2), y2 + f * (y1 - y2)))
    });
    smethod(p, "polar", |_, a| {
        let (len, ang) = (arg_num(a, 0, 0.0)?, arg_num(a, 1, 0.0)?);
        Ok(new_point(len * libm::cos(ang), len * libm::sin(ang)))
    });
}

// ------------------------------------------------------------------ Rectangle

fn rect4(t: Val) -> RF<(&'static mut Obj, f64, f64, f64, f64)> {
    let o = this_obj(t)?;
    let (x, y, w, h) = (snum(o, RX), snum(o, RY), snum(o, RW), snum(o, RH));
    Ok((o, x, y, w, h))
}

fn install_rectangle(c: &mut Classes) {
    let r = define_class("flash.geom", "Rectangle", vm().core.object);
    c.rectangle = r;
    for n in ["x", "y", "width", "height"] {
        field(r, n, Val::num(0.0), abi::K_NUMBER);
    }
    unsafe {
        (*r).native_ctor = Some(|t, a| {
            let o = this_obj(t)?;
            let v = nums(a, &[0.0, 0.0, 0.0, 0.0])?;
            for i in 0..4 {
                set_snum(o, i as u32, v[i]);
            }
            Ok(Val::UNDEF)
        })
    };
    accessor(
        r,
        "left",
        |t, _| Ok(Val::num(rect4(t)?.1)),
        |t, a| {
            let (o, x, _, w, _) = rect4(t)?;
            let v = arg_num(a, 0, 0.0)?;
            set_snum(o, RW, w + x - v);
            set_snum(o, RX, v);
            Ok(Val::UNDEF)
        },
    );
    accessor(
        r,
        "top",
        |t, _| Ok(Val::num(rect4(t)?.2)),
        |t, a| {
            let (o, _, y, _, h) = rect4(t)?;
            let v = arg_num(a, 0, 0.0)?;
            set_snum(o, RH, h + y - v);
            set_snum(o, RY, v);
            Ok(Val::UNDEF)
        },
    );
    accessor(
        r,
        "right",
        |t, _| {
            let (_, x, _, w, _) = rect4(t)?;
            Ok(Val::num(x + w))
        },
        |t, a| {
            let (o, x, ..) = rect4(t)?;
            set_snum(o, RW, arg_num(a, 0, 0.0)? - x);
            Ok(Val::UNDEF)
        },
    );
    accessor(
        r,
        "bottom",
        |t, _| {
            let (_, _, y, _, h) = rect4(t)?;
            Ok(Val::num(y + h))
        },
        |t, a| {
            let (o, _, y, ..) = rect4(t)?;
            set_snum(o, RH, arg_num(a, 0, 0.0)? - y);
            Ok(Val::UNDEF)
        },
    );
    accessor(
        r,
        "topLeft",
        |t, _| {
            let (_, x, y, ..) = rect4(t)?;
            Ok(new_point(x, y))
        },
        |t, a| {
            let (o, x, y, w, h) = rect4(t)?;
            let (px, py) = point_of(arg(a, 0))?.ok_or_else(|| null_arg("value"))?;
            set_snum(o, RW, w + x - px);
            set_snum(o, RH, h + y - py);
            set_snum(o, RX, px);
            set_snum(o, RY, py);
            Ok(Val::UNDEF)
        },
    );
    accessor(
        r,
        "bottomRight",
        |t, _| {
            let (_, x, y, w, h) = rect4(t)?;
            Ok(new_point(x + w, y + h))
        },
        |t, a| {
            let (o, x, y, ..) = rect4(t)?;
            let (px, py) = point_of(arg(a, 0))?.ok_or_else(|| null_arg("value"))?;
            set_snum(o, RW, px - x);
            set_snum(o, RH, py - y);
            Ok(Val::UNDEF)
        },
    );
    accessor(
        r,
        "size",
        |t, _| {
            let (_, _, _, w, h) = rect4(t)?;
            Ok(new_point(w, h))
        },
        |t, a| {
            let (o, ..) = rect4(t)?;
            let (px, py) = point_of(arg(a, 0))?.ok_or_else(|| null_arg("value"))?;
            set_snum(o, RW, px);
            set_snum(o, RH, py);
            Ok(Val::UNDEF)
        },
    );
    method(r, "clone", |t, _| {
        let (_, x, y, w, h) = rect4(t)?;
        Ok(new_rect(x, y, w, h))
    });
    method(r, "isEmpty", |t, _| {
        let (_, _, _, w, h) = rect4(t)?;
        Ok(Val::bool(!(w > 0.0 && h > 0.0)))
    });
    method(r, "setEmpty", |t, _| {
        let (o, ..) = rect4(t)?;
        for i in 0..4 {
            set_snum(o, i, 0.0);
        }
        Ok(Val::UNDEF)
    });
    method(r, "setTo", |t, a| {
        let (o, ..) = rect4(t)?;
        let v = nums(a, &[0.0, 0.0, 0.0, 0.0])?;
        for i in 0..4 {
            set_snum(o, i as u32, v[i]);
        }
        Ok(Val::UNDEF)
    });
    method(r, "copyFrom", |t, a| {
        let (o, ..) = rect4(t)?;
        let (x, y, w, h) = rect_of(arg(a, 0))?.ok_or_else(|| null_arg("sourceRect"))?;
        for (i, v) in [x, y, w, h].into_iter().enumerate() {
            set_snum(o, i as u32, v);
        }
        Ok(Val::UNDEF)
    });
    method(r, "contains", |t, a| {
        let (_, x, y, w, h) = rect4(t)?;
        let (px, py) = (arg_num(a, 0, 0.0)?, arg_num(a, 1, 0.0)?);
        Ok(Val::bool(px >= x && py >= y && px < x + w && py < y + h))
    });
    method(r, "containsPoint", |t, a| {
        let (_, x, y, w, h) = rect4(t)?;
        let (px, py) = point_of(arg(a, 0))?.ok_or_else(|| null_arg("point"))?;
        Ok(Val::bool(px >= x && py >= y && px < x + w && py < y + h))
    });
    method(r, "containsRect", |t, a| {
        let (_, x, y, w, h) = rect4(t)?;
        let (rx, ry, rw, rh) = rect_of(arg(a, 0))?.ok_or_else(|| null_arg("rect"))?;
        if rw <= 0.0 || rh <= 0.0 {
            return Ok(Val::bool(rx > x && ry > y && rx + rw < x + w && ry + rh < y + h));
        }
        Ok(Val::bool(rx >= x && ry >= y && rx + rw <= x + w && ry + rh <= y + h))
    });
    method(r, "intersects", |t, a| {
        let (_, x, y, w, h) = rect4(t)?;
        let (rx, ry, rw, rh) = rect_of(arg(a, 0))?.ok_or_else(|| null_arg("toIntersect"))?;
        Ok(Val::bool(intersect((x, y, w, h), (rx, ry, rw, rh)).is_some()))
    });
    method(r, "intersection", |t, a| {
        let (_, x, y, w, h) = rect4(t)?;
        let o = rect_of(arg(a, 0))?.ok_or_else(|| null_arg("toIntersect"))?;
        Ok(match intersect((x, y, w, h), o) {
            Some((x, y, w, h)) => new_rect(x, y, w, h),
            None => new_rect(0.0, 0.0, 0.0, 0.0),
        })
    });
    method(r, "union", |t, a| {
        let (_, x, y, w, h) = rect4(t)?;
        let (rx, ry, rw, rh) = rect_of(arg(a, 0))?.ok_or_else(|| null_arg("toUnion"))?;
        if w <= 0.0 || h <= 0.0 {
            return Ok(new_rect(rx, ry, rw, rh));
        }
        if rw <= 0.0 || rh <= 0.0 {
            return Ok(new_rect(x, y, w, h));
        }
        let (x0, y0) = (x.min(rx), y.min(ry));
        let (x1, y1) = ((x + w).max(rx + rw), (y + h).max(ry + rh));
        Ok(new_rect(x0, y0, x1 - x0, y1 - y0))
    });
    method(r, "offset", |t, a| {
        let (o, x, y, ..) = rect4(t)?;
        set_snum(o, RX, x + arg_num(a, 0, 0.0)?);
        set_snum(o, RY, y + arg_num(a, 1, 0.0)?);
        Ok(Val::UNDEF)
    });
    method(r, "offsetPoint", |t, a| {
        let (o, x, y, ..) = rect4(t)?;
        let (px, py) = point_of(arg(a, 0))?.ok_or_else(|| null_arg("point"))?;
        set_snum(o, RX, x + px);
        set_snum(o, RY, y + py);
        Ok(Val::UNDEF)
    });
    method(r, "inflate", |t, a| {
        let (o, x, y, w, h) = rect4(t)?;
        let (dx, dy) = (arg_num(a, 0, 0.0)?, arg_num(a, 1, 0.0)?);
        set_snum(o, RX, x - dx);
        set_snum(o, RY, y - dy);
        set_snum(o, RW, w + 2.0 * dx);
        set_snum(o, RH, h + 2.0 * dy);
        Ok(Val::UNDEF)
    });
    method(r, "equals", |t, a| {
        let (_, x, y, w, h) = rect4(t)?;
        Ok(Val::bool(rect_of(arg(a, 0))? == Some((x, y, w, h))))
    });
    method(r, "toString", |t, _| {
        let (_, x, y, w, h) = rect4(t)?;
        ok_str(&format!("(x={}, y={}, w={}, h={})", nstr(x), nstr(y), nstr(w), nstr(h)))
    });
}

pub fn intersect(a: (f64, f64, f64, f64), b: (f64, f64, f64, f64)) -> Option<(f64, f64, f64, f64)> {
    let x0 = a.0.max(b.0);
    let y0 = a.1.max(b.1);
    let x1 = (a.0 + a.2).min(b.0 + b.2);
    let y1 = (a.1 + a.3).min(b.1 + b.3);
    if x1 > x0 && y1 > y0 {
        Some((x0, y0, x1 - x0, y1 - y0))
    } else {
        None
    }
}

// ------------------------------------------------------------------ Matrix

fn install_matrix(c: &mut Classes) {
    let m = define_class("flash.geom", "Matrix", vm().core.object);
    c.matrix = m;
    for (n, d) in [("a", 1.0), ("b", 0.0), ("c", 0.0), ("d", 1.0), ("tx", 0.0), ("ty", 0.0)] {
        field(m, n, Val::num(d), abi::K_NUMBER);
    }
    unsafe {
        (*m).native_ctor = Some(|t, a| {
            let o = this_obj(t)?;
            let v = nums(a, &[1.0, 0.0, 0.0, 1.0, 0.0, 0.0])?;
            for i in 0..6 {
                set_snum(o, i as u32, v[i]);
            }
            Ok(Val::UNDEF)
        })
    };
    method(m, "identity", |t, _| {
        let (o, _) = this_matrix(t)?;
        set_matrix_slots(o, &Mat::IDENTITY);
        Ok(Val::UNDEF)
    });
    method(m, "clone", |t, _| Ok(new_matrix(&this_matrix(t)?.1)));
    method(m, "setTo", |t, a| {
        let (o, _) = this_matrix(t)?;
        let v = nums(a, &[1.0, 0.0, 0.0, 1.0, 0.0, 0.0])?;
        set_matrix_slots(o, &Mat { a: v[0], b: v[1], c: v[2], d: v[3], tx: v[4], ty: v[5] });
        Ok(Val::UNDEF)
    });
    method(m, "copyFrom", |t, a| {
        let (o, _) = this_matrix(t)?;
        let s = matrix_of(arg(a, 0))?.ok_or_else(|| null_arg("sourceMatrix"))?;
        set_matrix_slots(o, &s);
        Ok(Val::UNDEF)
    });
    method(m, "translate", |t, a| {
        let (o, mut x) = this_matrix(t)?;
        x.tx += arg_num(a, 0, 0.0)?;
        x.ty += arg_num(a, 1, 0.0)?;
        set_matrix_slots(o, &x);
        Ok(Val::UNDEF)
    });
    method(m, "scale", |t, a| {
        let (o, x) = this_matrix(t)?;
        let (sx, sy) = (arg_num(a, 0, 1.0)?, arg_num(a, 1, 1.0)?);
        let s = Mat { a: sx, b: 0.0, c: 0.0, d: sy, tx: 0.0, ty: 0.0 };
        set_matrix_slots(o, &s.mul(&x));
        Ok(Val::UNDEF)
    });
    method(m, "rotate", |t, a| {
        let (o, x) = this_matrix(t)?;
        let ang = arg_num(a, 0, 0.0)?;
        let (s, c) = (libm::sin(ang), libm::cos(ang));
        let r = Mat { a: c, b: s, c: -s, d: c, tx: 0.0, ty: 0.0 };
        set_matrix_slots(o, &r.mul(&x));
        Ok(Val::UNDEF)
    });
    method(m, "concat", |t, a| {
        let (o, x) = this_matrix(t)?;
        let other = matrix_of(arg(a, 0))?.ok_or_else(|| null_arg("m"))?;
        set_matrix_slots(o, &other.mul(&x));
        Ok(Val::UNDEF)
    });
    method(m, "invert", |t, _| {
        let (o, x) = this_matrix(t)?;
        set_matrix_slots(o, &x.invert());
        Ok(Val::UNDEF)
    });
    method(m, "createBox", |t, a| {
        let (o, _) = this_matrix(t)?;
        let v = nums(a, &[1.0, 1.0, 0.0, 0.0, 0.0])?;
        let (s, c) = (libm::sin(v[2]), libm::cos(v[2]));
        set_matrix_slots(o, &Mat { a: c * v[0], b: s * v[1], c: -s * v[0], d: c * v[1], tx: v[3], ty: v[4] });
        Ok(Val::UNDEF)
    });
    method(m, "createGradientBox", |t, a| {
        let (o, _) = this_matrix(t)?;
        let v = nums(a, &[0.0, 0.0, 0.0, 0.0, 0.0])?;
        let (w, h) = (v[0] / 1638.4, v[1] / 1638.4);
        let (s, c) = (libm::sin(v[2]), libm::cos(v[2]));
        set_matrix_slots(
            o,
            &Mat { a: c * w, b: s * h, c: -s * w, d: c * h, tx: v[3] + v[0] / 2.0, ty: v[4] + v[1] / 2.0 },
        );
        Ok(Val::UNDEF)
    });
    method(m, "transformPoint", |t, a| {
        let (_, x) = this_matrix(t)?;
        let (px, py) = point_of(arg(a, 0))?.ok_or_else(|| null_arg("point"))?;
        let (rx, ry) = x.apply(px, py);
        Ok(new_point(rx, ry))
    });
    method(m, "deltaTransformPoint", |t, a| {
        let (_, x) = this_matrix(t)?;
        let (px, py) = point_of(arg(a, 0))?.ok_or_else(|| null_arg("point"))?;
        Ok(new_point(x.a * px + x.c * py, x.b * px + x.d * py))
    });
    method(m, "toString", |t, _| {
        let (_, x) = this_matrix(t)?;
        ok_str(&format!(
            "(a={}, b={}, c={}, d={}, tx={}, ty={})",
            nstr(x.a),
            nstr(x.b),
            nstr(x.c),
            nstr(x.d),
            nstr(x.tx),
            nstr(x.ty)
        ))
    });
}

// ------------------------------------------------------------------ ColorTransform

fn install_color_transform(c: &mut Classes) {
    let ct = define_class("flash.geom", "ColorTransform", vm().core.object);
    c.color_transform = ct;
    for n in ["redMultiplier", "greenMultiplier", "blueMultiplier", "alphaMultiplier"] {
        field(ct, n, Val::num(1.0), abi::K_NUMBER);
    }
    for n in ["redOffset", "greenOffset", "blueOffset", "alphaOffset"] {
        field(ct, n, Val::num(0.0), abi::K_NUMBER);
    }
    unsafe {
        (*ct).native_ctor = Some(|t, a| {
            let o = this_obj(t)?;
            let v = nums(a, &[1.0, 1.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0])?;
            for i in 0..8 {
                set_snum(o, i as u32, v[i]);
            }
            Ok(Val::UNDEF)
        })
    };
    accessor(
        ct,
        "color",
        |t, _| {
            let o = this_obj(t)?;
            let (r, g, b) = (snum(o, 4) as i64 as u32, snum(o, 5) as i64 as u32, snum(o, 6) as i64 as u32);
            Ok(Val::uint(((r & 0xFF) << 16) | ((g & 0xFF) << 8) | (b & 0xFF)))
        },
        |t, a| {
            let o = this_obj(t)?;
            let c = conv::to_uint32(arg(a, 0))?;
            for i in 0..3 {
                set_snum(o, i, 0.0);
            }
            set_snum(o, 4, ((c >> 16) & 0xFF) as f64);
            set_snum(o, 5, ((c >> 8) & 0xFF) as f64);
            set_snum(o, 6, (c & 0xFF) as f64);
            Ok(Val::UNDEF)
        },
    );
    method(ct, "concat", |t, a| {
        let o = this_obj(t)?;
        let me = cxform_of(t)?.unwrap_or_default();
        let second = cxform_of(arg(a, 0))?.ok_or_else(|| null_arg("second"))?;
        // the result applies `second` first, then this
        let r = me.mul(&second);
        for i in 0..4 {
            set_snum(o, i as u32, r.mul[i]);
            set_snum(o, i as u32 + 4, r.add[i]);
        }
        Ok(Val::UNDEF)
    });
    method(ct, "toString", |t, _| {
        let c = cxform_of(t)?.unwrap_or_default();
        ok_str(&format!(
            "(redMultiplier={}, greenMultiplier={}, blueMultiplier={}, alphaMultiplier={}, redOffset={}, greenOffset={}, blueOffset={}, alphaOffset={})",
            nstr(c.mul[0]), nstr(c.mul[1]), nstr(c.mul[2]), nstr(c.mul[3]),
            nstr(c.add[0]), nstr(c.add[1]), nstr(c.add[2]), nstr(c.add[3])
        ))
    });
}

// ------------------------------------------------------------------ Transform

pub struct TransformData {
    pub target: Val,
}

impl NativeData for TransformData {
    fn trace(&self, m: &mut crate::gc::Marker) {
        m.val(self.target);
    }
    native_any!();
}

fn transform_target(t: Val) -> RF<&'static mut Obj> {
    let o = this_obj(t)?;
    let v = o.native::<TransformData>().map(|d| d.target).unwrap_or(Val::NULL);
    v.as_obj().ok_or_else(|| throw_error(ErrKind::Argument, "Error #2007: Parameter displayObject must be non-null."))
}

pub fn new_transform(target: Val) -> Val {
    let o = vm().alloc(cls().transform, ObjKind::Native(Box::new(TransformData { target })));
    Val::obj(o)
}

fn install_transform(c: &mut Classes) {
    use super::display as d;
    let t = define_class("flash.geom", "Transform", vm().core.object);
    c.transform = t;
    unsafe {
        (*t).alloc = Some(|_| ObjKind::Native(Box::new(TransformData { target: Val::NULL })));
        (*t).native_ctor = Some(|t, a| {
            let o = this_obj(t)?;
            if let Some(d) = o.native_mut::<TransformData>() {
                d.target = arg(a, 0);
            }
            Ok(Val::UNDEF)
        });
    }
    accessor(
        t,
        "matrix",
        |t, _| Ok(new_matrix(&d::disp(transform_target(t)?).matrix)),
        |t, a| {
            let o = transform_target(t)?;
            if let Some(m) = matrix_of(arg(a, 0))? {
                d::set_matrix(o, m);
            }
            Ok(Val::UNDEF)
        },
    );
    accessor(
        t,
        "colorTransform",
        |t, _| Ok(new_cxform(&d::disp(transform_target(t)?).cxform)),
        |t, a| {
            let o = transform_target(t)?;
            let c = cxform_of(arg(a, 0))?.ok_or_else(|| null_arg("value"))?;
            d::disp(o).cxform = c;
            Ok(Val::UNDEF)
        },
    );
    getter(t, "concatenatedMatrix", |t, _| Ok(new_matrix(&d::concat_matrix(transform_target(t)?))));
    getter(t, "concatenatedColorTransform", |t, _| {
        let mut o: *mut Obj = transform_target(t)?;
        let mut c = CxForm::IDENTITY;
        while !o.is_null() {
            let dd = d::disp(unsafe { &mut *o });
            c = dd.cxform.mul(&c);
            o = dd.parent;
        }
        Ok(new_cxform(&c))
    });
    getter(t, "pixelBounds", |t, _| {
        let o = transform_target(t)?;
        let m = d::concat_matrix(o);
        let b = m.transform_rect(&d::local_bounds(o));
        Ok(rect_val(&b))
    });
}

pub fn install(c: &mut Classes) {
    install_point(c);
    install_rectangle(c);
    install_matrix(c);
    install_color_transform(c);
    install_transform(c);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matrix_order_and_inverse() {
        let s = Mat { a: 2.0, b: 0.0, c: 0.0, d: 2.0, tx: 0.0, ty: 0.0 };
        let t = Mat { tx: 10.0, ..Mat::IDENTITY };
        // translate after scale, as m.scale(2,2); m.translate(10,0)
        let m = t.mul(&s);
        assert_eq!(m.apply(1.0, 1.0), (12.0, 2.0));
        let back = m.invert().apply(12.0, 2.0);
        assert!((back.0 - 1.0).abs() < 1e-12 && (back.1 - 1.0).abs() < 1e-12);
    }

    #[test]
    fn color_transform_concat() {
        let half = CxForm { mul: [0.5; 4], add: [0.0; 4] };
        let plus = CxForm { mul: [1.0; 4], add: [10.0; 4] };
        // plus applied after half: v * 0.5 + 10
        let c = plus.mul(&half);
        assert_eq!(c.mul[0], 0.5);
        assert_eq!(c.add[0], 10.0);
    }

    #[test]
    fn rect_bounds() {
        let r = Rect::xywh(0.0, 0.0, 10.0, 5.0);
        let rot = Mat { a: 0.0, b: 1.0, c: -1.0, d: 0.0, tx: 0.0, ty: 0.0 };
        let b = rot.transform_rect(&r);
        assert_eq!((b.w(), b.h()), (5.0, 10.0));
        assert!(Rect::EMPTY.is_empty_bounds());
    }
}
