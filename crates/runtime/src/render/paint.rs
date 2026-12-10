//! Paints (solid, gradient, bitmap), color transforms and blend modes, all on
//! premultiplied 0xAARRGGBB pixels.

use crate::flash::bitmapdata::{premul, unmul};
use crate::flash::geom::{CxForm, Mat};

// ------------------------------------------------------------------ color transforms

/// A color transform in integer form, as Flash applies it: multipliers in
/// 1/256 steps, offsets added after.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cx {
    pub mul: [i32; 4],
    pub add: [i32; 4],
}

impl Cx {
    pub const IDENTITY: Cx = Cx { mul: [256; 4], add: [0; 4] };

    pub fn from(c: &CxForm) -> Cx {
        let m = |v: f64| (v * 256.0).clamp(-65536.0, 65536.0) as i32;
        let a = |v: f64| v.clamp(-65536.0, 65536.0) as i32;
        Cx {
            mul: [m(c.mul[0]), m(c.mul[1]), m(c.mul[2]), m(c.mul[3])],
            add: [a(c.add[0]), a(c.add[1]), a(c.add[2]), a(c.add[3])],
        }
    }

    pub fn is_identity(&self) -> bool {
        *self == Cx::IDENTITY
    }

    /// Only the alpha multiplier differs from identity.
    pub fn alpha_only(&self) -> Option<u32> {
        if self.mul[0] == 256 && self.mul[1] == 256 && self.mul[2] == 256 && self.add == [0; 4] {
            Some(self.mul[3].clamp(0, 256) as u32)
        } else {
            None
        }
    }

    /// Transform a straight (not premultiplied) ARGB color.
    #[inline]
    pub fn apply_straight(&self, c: u32) -> u32 {
        let ch = |v: u32, i: usize| -> u32 { (((v as i32 * self.mul[i]) >> 8) + self.add[i]).clamp(0, 255) as u32 };
        let r = ch((c >> 16) & 0xFF, 0);
        let g = ch((c >> 8) & 0xFF, 1);
        let b = ch(c & 0xFF, 2);
        let a = ch(c >> 24, 3);
        (a << 24) | (r << 16) | (g << 8) | b
    }

    /// Transform a premultiplied pixel.
    #[inline]
    pub fn apply(&self, p: u32) -> u32 {
        if let Some(k) = self.alpha_only() {
            return scale(p, k);
        }
        if p == 0 && self.add[3] <= 0 {
            return 0;
        }
        premul(self.apply_straight(unmul(p)))
    }
}

/// Multiply all four channels of a premultiplied pixel by k/256.
#[inline(always)]
pub fn scale(p: u32, k: u32) -> u32 {
    if k >= 256 {
        return p;
    }
    let rb = ((p & 0x00FF_00FF) * k >> 8) & 0x00FF_00FF;
    let ag = (((p >> 8) & 0x00FF_00FF) * k) & 0xFF00_FF00;
    rb | ag
}

/// Source over destination, both premultiplied.
#[inline(always)]
pub fn over(dst: u32, src: u32) -> u32 {
    let sa = src >> 24;
    if sa == 255 {
        return src;
    }
    if sa == 0 && src == 0 {
        return dst;
    }
    let inv = 255 - sa;
    // dst * inv / 255 per channel (two channels per lane), with rounding
    let rb = (dst & 0x00FF_00FF) * inv + 0x0080_0080;
    let rb = ((rb + ((rb >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF;
    let ag = ((dst >> 8) & 0x00FF_00FF) * inv + 0x0080_0080;
    let ag = (ag + ((ag >> 8) & 0x00FF_00FF)) & 0xFF00_FF00;
    add_sat(rb | ag, src)
}

#[inline]
fn add_sat(a: u32, b: u32) -> u32 {
    let ch = |s: u32| (((a >> s) & 0xFF) + ((b >> s) & 0xFF)).min(255) << s;
    ch(24) | ch(16) | ch(8) | ch(0)
}

// ------------------------------------------------------------------ blend modes

pub const B_NORMAL: u8 = 0;
pub const B_LAYER: u8 = 1;
pub const B_MULTIPLY: u8 = 2;
pub const B_SCREEN: u8 = 3;
pub const B_LIGHTEN: u8 = 4;
pub const B_DARKEN: u8 = 5;
pub const B_DIFFERENCE: u8 = 6;
pub const B_ADD: u8 = 7;
pub const B_SUBTRACT: u8 = 8;
pub const B_INVERT: u8 = 9;
pub const B_ALPHA: u8 = 10;
pub const B_ERASE: u8 = 11;
pub const B_OVERLAY: u8 = 12;
pub const B_HARDLIGHT: u8 = 13;

/// Blend a premultiplied source pixel onto a premultiplied destination.
/// Integer arithmetic with the same results as `blend_float`: every
/// channel is N/255 rounded, where N is an exact integer that can never sit
/// on a rounding tie, so the float version's tiny errors never matter.
#[inline]
pub fn blend(mode: u8, d: u32, s: u32) -> u32 {
    match mode {
        B_NORMAL | B_LAYER | B_ADD | B_ERASE | B_ALPHA => blend_float(mode, d, s),
        _ => {
            if s >> 24 == 0 {
                return d;
            }
            let (sa, da) = ((s >> 24) as i32, (d >> 24) as i32);
            let ch = |sh: u32| -> u32 {
                let (sc, dc) = (((s >> sh) & 0xFF) as i32, ((d >> sh) & 0xFF) as i32);
                let both = match mode {
                    B_MULTIPLY => sc * dc,
                    B_SCREEN => sc * da + dc * sa - sc * dc,
                    B_LIGHTEN => (sc * da).max(dc * sa),
                    B_DARKEN => (sc * da).min(dc * sa),
                    B_DIFFERENCE => (sc * da - dc * sa).abs(),
                    B_SUBTRACT => (dc * sa - sc * da).max(0),
                    B_INVERT => (da - dc) * sa,
                    B_OVERLAY => {
                        if 2 * dc <= da {
                            2 * sc * dc
                        } else {
                            sa * da - 2 * (da - dc) * (sa - sc)
                        }
                    }
                    B_HARDLIGHT => {
                        if 2 * sc <= sa {
                            2 * sc * dc
                        } else {
                            sa * da - 2 * (da - dc) * (sa - sc)
                        }
                    }
                    _ => sc * da,
                };
                let n = if mode == B_INVERT { both + dc * (255 - sa) } else { both + sc * (255 - da) + dc * (255 - sa) };
                ((n.clamp(0, 255 * 255) + 127) / 255) as u32
            };
            let a = if mode == B_INVERT { da as u32 } else { ((sa * 255 + da * 255 - sa * da + 127) / 255) as u32 };
            (a << 24) | (ch(16) << 16) | (ch(8) << 8) | ch(0)
        }
    }
}

/// The reference version of `blend`, in floating point.
#[inline(never)]
pub fn blend_float(mode: u8, d: u32, s: u32) -> u32 {
    match mode {
        B_NORMAL | B_LAYER => over(d, s),
        B_ADD => add_sat(d, s),
        B_ERASE => {
            let k = 255 - (s >> 24);
            scale(d, k + (k >> 7))
        }
        B_ALPHA => {
            let k = s >> 24;
            scale(d, k + (k >> 7))
        }
        _ => {
            if s >> 24 == 0 {
                return d;
            }
            let f = |v: u32, sh: u32| ((v >> sh) & 0xFF) as f32 / 255.0;
            let (sa, da) = (f(s, 24), f(d, 24));
            let mut out = 0u32;
            for sh in [16u32, 8, 0] {
                let (sc, dc) = (f(s, sh), f(d, sh));
                let both = match mode {
                    B_MULTIPLY => sc * dc,
                    B_SCREEN => sc * da + dc * sa - sc * dc,
                    B_LIGHTEN => (sc * da).max(dc * sa),
                    B_DARKEN => (sc * da).min(dc * sa),
                    B_DIFFERENCE => (sc * da - dc * sa).abs(),
                    B_SUBTRACT => (dc * sa - sc * da).max(0.0),
                    B_INVERT => (da - dc) * sa,
                    B_OVERLAY => {
                        if 2.0 * dc <= da {
                            2.0 * sc * dc
                        } else {
                            sa * da - 2.0 * (da - dc) * (sa - sc)
                        }
                    }
                    B_HARDLIGHT => {
                        if 2.0 * sc <= sa {
                            2.0 * sc * dc
                        } else {
                            sa * da - 2.0 * (da - dc) * (sa - sc)
                        }
                    }
                    _ => sc * da,
                };
                let v = both + sc * (1.0 - da) + dc * (1.0 - sa);
                let v = if mode == B_INVERT { both + dc * (1.0 - sa) } else { v };
                out |= ((v.clamp(0.0, 1.0) * 255.0 + 0.5) as u32) << sh;
            }
            let a = if mode == B_INVERT { da } else { sa + da - sa * da };
            out | (((a.clamp(0.0, 1.0) * 255.0 + 0.5) as u32) << 24)
        }
    }
}

// ------------------------------------------------------------------ gradients

#[derive(Clone, Debug)]
pub struct Gradient {
    pub radial: bool,
    /// (ratio 0..=255, straight ARGB)
    pub stops: Vec<(u8, u32)>,
    /// gradient space (-819.2..819.2) to shape space
    pub matrix: Mat,
    /// 0 pad, 1 reflect, 2 repeat
    pub spread: u8,
    pub linear_rgb: bool,
    pub focal: f64,
}

fn to_linear(v: f64) -> f64 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        libm::pow((v + 0.055) / 1.055, 2.4)
    }
}

fn from_linear(v: f64) -> f64 {
    if v <= 0.0031308 {
        v * 12.92
    } else {
        1.055 * libm::pow(v, 1.0 / 2.4) - 0.055
    }
}

/// 256-entry premultiplied color table for a gradient after a color transform.
pub fn gradient_lut(g: &Gradient, cx: &Cx) -> Box<[u32; 256]> {
    let mut lut = Box::new([0u32; 256]);
    if g.stops.is_empty() {
        return lut;
    }
    let stops: Vec<(u8, u32)> = g.stops.iter().map(|&(r, c)| (r, cx.apply_straight(c))).collect();
    let chan = |c: u32, s: u32| ((c >> s) & 0xFF) as f64 / 255.0;
    for (i, slot) in lut.iter_mut().enumerate() {
        let i8 = i as u8;
        let k = stops.iter().position(|&(r, _)| r >= i8);
        let c = match k {
            None => stops.last().unwrap().1,
            Some(0) => stops[0].1,
            Some(k) => {
                let (r0, c0) = stops[k - 1];
                let (r1, c1) = stops[k];
                let t = if r1 == r0 { 1.0 } else { (i as f64 - r0 as f64) / (r1 as f64 - r0 as f64) };
                let mut out = 0u32;
                for s in [24u32, 16, 8, 0] {
                    let (a, b) = (chan(c0, s), chan(c1, s));
                    let v = if g.linear_rgb && s != 24 {
                        from_linear(to_linear(a) + (to_linear(b) - to_linear(a)) * t)
                    } else {
                        a + (b - a) * t
                    };
                    out |= ((v.clamp(0.0, 1.0) * 255.0 + 0.5) as u32) << s;
                }
                out
            }
        };
        *slot = premul(c);
    }
    lut
}

/// Gradient position for a point in gradient space, before spreading.
#[inline]
fn grad_t(radial: bool, focal: f64, gx: f64, gy: f64) -> f64 {
    if !radial {
        return (gx + 819.2) / 1638.4;
    }
    let (x, y) = (gx / 819.2, gy / 819.2);
    if focal == 0.0 {
        return libm::sqrt(x * x + y * y);
    }
    // ray from the focal point through (x, y) to the unit circle
    let f = focal.clamp(-0.98, 0.98);
    let (dx, dy) = (x - f, y);
    let a = dx * dx + dy * dy;
    if a < 1e-12 {
        return 0.0;
    }
    let b = 2.0 * f * dx;
    let c = f * f - 1.0;
    let s = (-b + libm::sqrt((b * b - 4.0 * a * c).max(0.0))) / (2.0 * a);
    if s <= 0.0 {
        1.0
    } else {
        1.0 / s
    }
}

#[inline]
fn spread(t: f64, mode: u8) -> usize {
    let t = match mode {
        1 => {
            let m = t.rem_euclid(2.0);
            if m > 1.0 {
                2.0 - m
            } else {
                m
            }
        }
        2 => t.rem_euclid(1.0),
        _ => t.clamp(0.0, 1.0),
    };
    ((t * 255.0 + 0.5) as usize).min(255)
}

// ------------------------------------------------------------------ paints

/// Pixels of a bitmap, premultiplied, row-major.
pub struct Bits<'a> {
    pub px: &'a [u32],
    pub w: u32,
    pub h: u32,
}

pub enum Paint<'a> {
    Solid(u32),
    Gradient { lut: Box<[u32; 256]>, inv: Mat, radial: bool, focal: f64, spread: u8 },
    Bitmap { bits: Bits<'a>, inv: Mat, repeat: bool, smooth: bool, cx: Cx },
}

impl Paint<'_> {
    /// Fill `dst[x0..]` (one row at `y`) through the coverage values.
    pub fn span(&self, dst: &mut [u32], x0: i32, y: i32, cov: &[f32], blend_mode: u8) {
        match self {
            Paint::Solid(c) => {
                let c = *c;
                for (d, &k) in dst.iter_mut().zip(cov) {
                    if k <= 0.0 {
                        continue;
                    }
                    if k >= 1.0 && c >> 24 == 255 && blend_mode == B_NORMAL {
                        *d = c;
                        continue;
                    }
                    let s = if k >= 1.0 { c } else { scale(c, (k * 256.0) as u32) };
                    *d = if blend_mode == B_NORMAL { over(*d, s) } else { blend(blend_mode, *d, s) };
                }
            }
            Paint::Gradient { lut, inv, radial, focal, spread: sp } => {
                let py = y as f64 + 0.5;
                for (i, (d, &k)) in dst.iter_mut().zip(cov).enumerate() {
                    if k <= 0.0 {
                        continue;
                    }
                    let px = (x0 + i as i32) as f64 + 0.5;
                    let (gx, gy) = inv.apply(px, py);
                    let c = lut[spread(grad_t(*radial, *focal, gx, gy), *sp)];
                    let s = if k >= 1.0 { c } else { scale(c, (k * 256.0) as u32) };
                    *d = blend(blend_mode, *d, s);
                }
            }
            Paint::Bitmap { bits, inv, repeat, smooth, cx } => {
                if bits.w == 0 || bits.h == 0 {
                    return;
                }
                let ident = cx.is_identity();
                let fast = ident && blend_mode == B_NORMAL;
                #[inline(always)]
                fn put_fast(d: &mut u32, c: u32, k: f32) {
                    if k >= 1.0 {
                        *d = if c >= 0xFF00_0000 { c } else { over(*d, c) };
                    } else {
                        *d = over(*d, scale(c, (k * 256.0) as u32));
                    }
                }
                let put = |d: &mut u32, c: u32, k: f32| {
                    if fast {
                        put_fast(d, c, k);
                        return;
                    }
                    put_slow(d, c, k, cx, blend_mode);
                };
                let (u0, v0) = inv.apply(x0 as f64 + 0.5, y as f64 + 0.5);
                // whole-pixel translation: copy rows directly
                if inv.a == 1.0 && inv.b == 0.0 && inv.c == 0.0 && inv.d == 1.0 {
                    let aligned = !*smooth || ((u0 - 0.5).fract() == 0.0 && (v0 - 0.5).fract() == 0.0);
                    if aligned {
                        let sx = u0.floor() as i64;
                        let sy = v0.floor() as i64;
                        let n = cov.len() as i64;
                        let inside = sy >= 0 && sy < bits.h as i64 && sx >= 0 && sx + n <= bits.w as i64;
                        if inside {
                            let row = &bits.px[(sy as usize) * bits.w as usize + sx as usize..][..cov.len()];
                            for ((d, &k), &c) in dst.iter_mut().zip(cov).zip(row) {
                                if k > 0.0 {
                                    put(d, c, k);
                                }
                            }
                        } else {
                            let yy = wrap(sy, bits.h, *repeat) as usize * bits.w as usize;
                            for (i, (d, &k)) in dst.iter_mut().zip(cov).enumerate() {
                                if k > 0.0 {
                                    let xx = wrap(sx + i as i64, bits.w, *repeat) as usize;
                                    put(d, bits.px[yy + xx], k);
                                }
                            }
                        }
                        return;
                    }
                }
                // 16.16 fixed point, stepped per pixel
                let fx = |v: f64| (v * 65536.0).clamp(-1.0e15, 1.0e15) as i64;
                let (mut u, mut v) = (fx(u0), fx(v0));
                let (du, dv) = (fx(inv.a), fx(inv.b));
                if *smooth {
                    ROW.with(|row| {
                        let mut row = row.borrow_mut();
                        row.resize(cov.len(), 0);
                        bilinear_row(bits, u, v, du, dv, *repeat, cov, &mut row);
                        for ((d, &k), &c) in dst.iter_mut().zip(cov).zip(row.iter()) {
                            if k > 0.0 {
                                put(d, c, k);
                            }
                        }
                    });
                    return;
                }
                for (d, &k) in dst.iter_mut().zip(cov) {
                    if k > 0.0 {
                        put(d, sample_nearest_fx(bits, u, v, *repeat), k);
                    }
                    u += du;
                    v += dv;
                }
            }
        }
    }
}

#[inline(never)]
fn put_slow(d: &mut u32, c: u32, k: f32, cx: &Cx, mode: u8) {
    let c = cx.apply(c);
    let s = if k >= 1.0 { c } else { scale(c, (k * 256.0) as u32) };
    *d = if mode == B_NORMAL { over(*d, s) } else { blend(mode, *d, s) };
}

#[inline(always)]
fn wrap(v: i64, n: u32, repeat: bool) -> u32 {
    if repeat {
        v.rem_euclid(n as i64) as u32
    } else {
        v.clamp(0, n as i64 - 1) as u32
    }
}

#[inline(always)]
fn sample_nearest_fx(b: &Bits, u: i64, v: i64, repeat: bool) -> u32 {
    let x = wrap(u >> 16, b.w, repeat);
    let y = wrap(v >> 16, b.h, repeat);
    b.px[(y * b.w + x) as usize]
}

#[inline(always)]
fn sample_bilinear_fx(b: &Bits, u: i64, v: i64, repeat: bool) -> u32 {
    let (u, v) = (u - 0x8000, v - 0x8000);
    let (x0, y0) = (u >> 16, v >> 16);
    let (tx, ty) = (((u >> 8) & 0xFF) as u32, ((v >> 8) & 0xFF) as u32);
    let (w, h) = (b.w as i64, b.h as i64);
    if !repeat && x0 >= 0 && y0 >= 0 && x0 + 1 < w && y0 + 1 < h {
        let i = (y0 * w + x0) as usize;
        // in bounds: checked above
        let (p00, p10, p01, p11) = unsafe {
            (*b.px.get_unchecked(i), *b.px.get_unchecked(i + 1), *b.px.get_unchecked(i + w as usize), *b.px.get_unchecked(i + w as usize + 1))
        };
        return lerp2(lerp2(p00, p10, tx), lerp2(p01, p11, tx), ty);
    }
    let (xa, xb, ya, yb) = (wrap(x0, b.w, repeat), wrap(x0 + 1, b.w, repeat), wrap(y0, b.h, repeat), wrap(y0 + 1, b.h, repeat));
    let p = |x: u32, y: u32| b.px[(y * b.w + x) as usize];
    lerp2(lerp2(p(xa, ya), p(xb, ya), tx), lerp2(p(xa, yb), p(xb, yb), tx), ty)
}

thread_local! {
    /// one row of bitmap samples
    static ROW: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Bilinear samples along a row: `out[i]` is the color at (u, v) + i * (du,
/// dv), in 16.16 fixed point. Pixels with no coverage are skipped. Gives the
/// same values as `sample_bilinear_fx`.
#[allow(clippy::too_many_arguments)]
fn bilinear_row(b: &Bits, mut u: i64, mut v: i64, du: i64, dv: i64, repeat: bool, cov: &[f32], out: &mut [u32]) {
    let (w, h) = (b.w as i64, b.h as i64);
    let n = out.len() as i64;
    if dv == 0 && n > 0 {
        // the span stays on one pair of source rows: find the columns that
        // need no edge handling, and sample them in a tight loop
        let sv = v - 0x8000;
        let y0 = sv >> 16;
        if y0 >= 0 && y0 + 1 < h {
            let ty = ((sv >> 8) & 0xFF) as u32;
            // first and last i with 0 <= x0(i) and x0(i) + 1 < w
            let x0_at = |i: i64| (u + du * i - 0x8000) >> 16;
            let inside = |i: i64| {
                let x = x0_at(i);
                x >= 0 && x + 1 < w
            };
            let (mut a, mut z) = (0i64, n);
            while a < n && !inside(a) {
                a += 1;
            }
            while z > a && !inside(z - 1) {
                z -= 1;
            }
            // columns step monotonically, so a..z is one run
            for i in (0..a).chain(z..n) {
                if cov[i as usize] > 0.0 {
                    out[i as usize] = sample_bilinear_fx(b, u + du * i, v, repeat);
                }
            }
            let row = unsafe { b.px.as_ptr().add((y0 * w) as usize) };
            let mut su = u + du * a - 0x8000;
            for o in &mut out[a as usize..z as usize] {
                let x0 = (su >> 16) as usize;
                let tx = ((su >> 8) & 0xFF) as u32;
                // in bounds: a..z holds only columns inside the bitmap
                *o = unsafe { bilerp(row.add(x0), w as usize, tx, ty) };
                su += du;
            }
            return;
        }
    }
    for (o, &k) in out.iter_mut().zip(cov) {
        if k > 0.0 {
            let (su, sv) = (u - 0x8000, v - 0x8000);
            let (x0, y0) = (su >> 16, sv >> 16);
            *o = if x0 >= 0 && y0 >= 0 && x0 + 1 < w && y0 + 1 < h {
                let (tx, ty) = (((su >> 8) & 0xFF) as u32, ((sv >> 8) & 0xFF) as u32);
                // in bounds: checked above
                unsafe { bilerp(b.px.as_ptr().add((y0 * w + x0) as usize), w as usize, tx, ty) }
            } else {
                sample_bilinear_fx(b, u, v, repeat)
            };
        }
        u += du;
        v += dv;
    }
}

/// Bilinear blend of the 2x2 pixels at `p` (rows `w` apart): the same
/// arithmetic as `lerp2(lerp2(p00, p10, tx), lerp2(p01, p11, tx), ty)`,
/// with each channel in a 16-bit lane.
#[cfg(all(target_arch = "x86_64", target_feature = "sse4.1"))]
#[inline(always)]
unsafe fn bilerp(p: *const u32, w: usize, tx: u32, ty: u32) -> u32 {
    use std::arch::x86_64::*;
    const ONES: u64 = 0x0001_0001_0001_0001;
    let top = _mm_cvtepu8_epi16(_mm_loadl_epi64(p as *const __m128i));
    let bot = _mm_cvtepu8_epi16(_mm_loadl_epi64(p.add(w) as *const __m128i));
    // [left x (256 - tx) | right x tx], per row
    let wx = _mm_set_epi64x((tx as u64 * ONES) as i64, ((256 - tx) as u64 * ONES) as i64);
    let (mt, mb) = (_mm_mullo_epi16(top, wx), _mm_mullo_epi16(bot, wx));
    // [top | bottom] = left + right, each at most 255 * 256
    let rows = _mm_srli_epi16(_mm_add_epi16(_mm_unpacklo_epi64(mt, mb), _mm_unpackhi_epi64(mt, mb)), 8);
    let wy = _mm_set_epi64x((ty as u64 * ONES) as i64, ((256 - ty) as u64 * ONES) as i64);
    let m = _mm_mullo_epi16(rows, wy);
    let r = _mm_srli_epi16(_mm_add_epi16(m, _mm_unpackhi_epi64(m, m)), 8);
    _mm_cvtsi128_si32(_mm_packus_epi16(r, r)) as u32
}

#[cfg(not(all(target_arch = "x86_64", target_feature = "sse4.1")))]
#[inline(always)]
unsafe fn bilerp(p: *const u32, w: usize, tx: u32, ty: u32) -> u32 {
    let (p00, p10, p01, p11) = (*p, *p.add(1), *p.add(w), *p.add(w + 1));
    lerp2(lerp2(p00, p10, tx), lerp2(p01, p11, tx), ty)
}

/// Blend two premultiplied pixels by t/256, two channels per lane.
#[inline(always)]
fn lerp2(a: u32, c: u32, t: u32) -> u32 {
    let it = 256 - t;
    let rb = ((a & 0x00FF_00FF) * it + (c & 0x00FF_00FF) * t) >> 8;
    let ag = ((a >> 8) & 0x00FF_00FF) * it + ((c >> 8) & 0x00FF_00FF) * t;
    (rb & 0x00FF_00FF) | (ag & 0xFF00_FF00)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integer_blend_modes_match_float() {
        // every mode on a spread of premultiplied pixel pairs
        let mut rng = 0x1234_5678u32;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            rng
        };
        let px = |r: &mut dyn FnMut() -> u32| premul(r());
        for mode in 2..=13u8 {
            for _ in 0..200_000 {
                let (d, s) = (px(&mut next), px(&mut next));
                assert_eq!(blend(mode, d, s), blend_float(mode, d, s), "mode {mode}: {d:08x} {s:08x}");
            }
            for a in (0..=255u32).step_by(15) {
                for c in 0..=a {
                    let p = (a << 24) | (c << 16) | ((a - c) << 8) | (c / 2);
                    let q = (255 << 24) | (c << 16) | (a << 8) | 128;
                    assert_eq!(blend(mode, p, q), blend_float(mode, p, q), "mode {mode}");
                    assert_eq!(blend(mode, q, p), blend_float(mode, q, p), "mode {mode}");
                }
            }
        }
    }

    #[test]
    fn over_matches_reference() {
        assert_eq!(over(0xFF00_00FF, 0xFFFF_0000), 0xFFFF_0000);
        assert_eq!(over(0xFF00_00FF, 0), 0xFF00_00FF);
        // half-transparent red over opaque blue
        assert_eq!(over(0xFF00_00FF, 0x8080_0000), 0xFF80_007F);
    }

    #[test]
    fn bilinear_row_matches_scalar() {
        let mut seed = 12345u32;
        let mut rnd = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let src: Vec<u32> = (0..37 * 23).map(|_| premul(rnd())).collect();
        let bits = Bits { px: &src, w: 37, h: 23 };
        for repeat in [false, true] {
            for _ in 0..200 {
                let fx = |v: f64| (v * 65536.0) as i64;
                let (u, v) = (fx(rnd() as f64 / u32::MAX as f64 * 50.0 - 5.0), fx(rnd() as f64 / u32::MAX as f64 * 30.0 - 3.0));
                let (du, mut dv) = (fx(rnd() as f64 / u32::MAX as f64 * 2.0 - 1.0), fx(rnd() as f64 / u32::MAX as f64 - 0.5));
                if rnd() % 2 == 0 {
                    dv = 0;
                }
                let cov = vec![1.0f32; 40];
                let mut out = vec![0u32; 40];
                bilinear_row(&bits, u, v, du, dv, repeat, &cov, &mut out);
                for (i, &o) in out.iter().enumerate() {
                    let i = i as i64;
                    assert_eq!(o, sample_bilinear_fx(&bits, u + du * i, v + dv * i, repeat));
                }
            }
        }
    }

    #[test]
    fn gradient_lut_ends() {
        let g = Gradient {
            radial: false,
            stops: vec![(0, 0xFF00_0000), (255, 0xFFFF_FFFF)],
            matrix: Mat::IDENTITY,
            spread: 0,
            linear_rgb: false,
            focal: 0.0,
        };
        let l = gradient_lut(&g, &Cx::IDENTITY);
        assert_eq!(l[0], 0xFF00_0000);
        assert_eq!(l[255], 0xFFFF_FFFF);
        assert_eq!(l[128] & 0xFF, 128);
    }
}

#[cfg(test)]
mod bench {
    use super::*;

    #[test]
    #[ignore]
    fn bench_bitmap_span() {
        let src: Vec<u32> = (0..1800 * 1020).map(|i| 0xFF00_0000 | i as u32).collect();
        let bits = Bits { px: &src, w: 1800, h: 1020 };
        // GCCS_BENCH_INV=k: device-to-source scale (default 1.65, a downscale)
        let k: f64 = std::env::var("GCCS_BENCH_INV").ok().and_then(|v| v.parse().ok()).unwrap_or(1.6544);
        let inv = Mat { a: k, b: 0.0, c: 0.0, d: k, tx: 0.0, ty: 0.0 };
        let smooth = std::env::var_os("NOSMOOTH").is_none();
        let p = Paint::Bitmap { bits, inv, repeat: false, smooth, cx: Cx::IDENTITY };
        let mut dst = vec![0xFF00_0000u32; 1088];
        let cov = vec![1.0f32; 1088];
        let t = std::time::Instant::now();
        for y in 0..612 {
            p.span(&mut dst, 0, y, &cov, B_NORMAL);
        }
        eprintln!("bitmap span: {:.2} ns/px", t.elapsed().as_secs_f64() * 1e9 / (1088.0 * 612.0));
        let Paint::Bitmap { bits, .. } = &p else { return };
        let t = std::time::Instant::now();
        let fx = |v: f64| (v * 65536.0) as i64;
        for y in 0..612 {
            bilinear_row(bits, 0, fx(y as f64 * k), fx(k), 0, false, &cov, &mut dst);
        }
        eprintln!("bilinear samples only: {:.2} ns/px ({:x})", t.elapsed().as_secs_f64() * 1e9 / (1088.0 * 612.0), dst[5]);
    }
}

