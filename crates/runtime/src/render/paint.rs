//! Paints (solid, gradient, bitmap), color transforms and blend modes, all on
//! premultiplied 0xAARRGGBB pixels.

use crate::flash::bitmapdata::premul;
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
    #[cfg(test)]
    #[inline]
    pub fn apply(&self, p: u32) -> u32 {
        self.prepare().apply(p)
    }

    /// `apply` without its shortcuts, channel by channel (the reference).
    #[cfg(any(test, not(all(target_arch = "x86_64", target_feature = "sse4.1"))))]
    pub fn apply_scalar(&self, p: u32) -> u32 {
        premul(self.apply_straight(crate::flash::bitmapdata::unmul(p)))
    }

    /// The transform made ready for many pixels.
    #[inline]
    pub fn prepare(&self) -> CxPrepared {
        CxPrepared::new(self)
    }
}

/// A color transform ready to apply to many pixels: its shortcuts decided
/// once, its terms in vector lanes.
#[derive(Clone, Copy)]
pub struct CxPrepared {
    cx: Cx,
    alpha: Option<u32>,
    #[cfg(all(target_arch = "x86_64", target_feature = "sse4.1"))]
    mul: std::arch::x86_64::__m128i,
    #[cfg(all(target_arch = "x86_64", target_feature = "sse4.1"))]
    add: std::arch::x86_64::__m128i,
}

impl CxPrepared {
    #[inline]
    fn new(cx: &Cx) -> CxPrepared {
        #[cfg(all(target_arch = "x86_64", target_feature = "sse4.1"))]
        // SAFETY: the target has SSE4.1
        let (mul, add) = unsafe {
            use std::arch::x86_64::_mm_set_epi32;
            // lanes: blue, green, red, alpha
            (_mm_set_epi32(cx.mul[3], cx.mul[0], cx.mul[1], cx.mul[2]), _mm_set_epi32(cx.add[3], cx.add[0], cx.add[1], cx.add[2]))
        };
        CxPrepared {
            cx: *cx,
            alpha: cx.alpha_only(),
            #[cfg(all(target_arch = "x86_64", target_feature = "sse4.1"))]
            mul,
            #[cfg(all(target_arch = "x86_64", target_feature = "sse4.1"))]
            add,
        }
    }

    #[inline(always)]
    pub fn apply(&self, p: u32) -> u32 {
        if let Some(k) = self.alpha {
            return scale(p, k);
        }
        if p == 0 && self.cx.add[3] <= 0 {
            return 0;
        }
        #[cfg(all(target_arch = "x86_64", target_feature = "sse4.1"))]
        // SAFETY: the target has SSE4.1
        return unsafe { self.apply_sse(p) };
        #[cfg(not(all(target_arch = "x86_64", target_feature = "sse4.1")))]
        self.cx.apply_scalar(p)
    }

    /// `unmul`, `apply_straight` and `premul` with the four channels in
    /// 32-bit lanes: the same arithmetic, so the same results.
    #[cfg(all(target_arch = "x86_64", target_feature = "sse4.1"))]
    #[inline(always)]
    unsafe fn apply_sse(&self, p: u32) -> u32 {
        use std::arch::x86_64::*;
        let mut v = _mm_cvtepu8_epi32(_mm_cvtsi32_si128(p as i32));
        let a = p >> 24;
        if a != 255 {
            let k = crate::flash::bitmapdata::UNMUL[a as usize];
            let m = _mm_srli_epi32(_mm_add_epi32(_mm_mullo_epi32(v, _mm_set1_epi32(k as i32)), _mm_set1_epi32(0x8000)), 16);
            let m = _mm_min_epu32(m, _mm_set1_epi32(255));
            // alpha stays as it is
            v = _mm_blend_epi16(m, v, 0b1100_0000);
        }
        let t = _mm_add_epi32(_mm_srai_epi32(_mm_mullo_epi32(v, self.mul), 8), self.add);
        let t = _mm_min_epi32(_mm_max_epi32(t, _mm_setzero_si128()), _mm_set1_epi32(255));
        let a2 = _mm_extract_epi32(t, 3);
        let out = if a2 == 255 {
            t
        } else {
            // (v * a + 127) / 255, exactly (see the test)
            let x = _mm_add_epi32(_mm_mullo_epi32(t, _mm_set1_epi32(a2)), _mm_set1_epi32(127));
            let q = _mm_srli_epi32(_mm_add_epi32(_mm_add_epi32(x, _mm_set1_epi32(1)), _mm_srli_epi32(x, 8)), 8);
            _mm_blend_epi16(q, t, 0b1100_0000)
        };
        let w = _mm_packus_epi32(out, out);
        _mm_cvtsi128_si32(_mm_packus_epi16(w, w)) as u32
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

/// The channels added, each at most 255 (two channels per word, a carry
/// into bit 8 of one filling its low byte).
#[inline(always)]
pub fn add_sat(a: u32, b: u32) -> u32 {
    let sum = |a: u32, b: u32| {
        let s = (a & 0x00FF_00FF) + (b & 0x00FF_00FF);
        let c = (s >> 8) & 0x0001_0001;
        (s | ((c << 8) - c)) & 0x00FF_00FF
    };
    sum(a, b) | sum(a >> 8, b >> 8) << 8
}

/// `over` without its shortcuts, for loops the compiler vectorizes. The
/// same results: with alpha 255 nothing of the destination is left, and an
/// empty source leaves (d * 255 + 128) / 255 rounded = d.
#[inline(always)]
fn over_plain(dst: u32, src: u32) -> u32 {
    let inv = 255 - (src >> 24);
    let rb = (dst & 0x00FF_00FF) * inv + 0x0080_0080;
    let rb = ((rb + ((rb >> 8) & 0x00FF_00FF)) >> 8) & 0x00FF_00FF;
    let ag = ((dst >> 8) & 0x00FF_00FF) * inv + 0x0080_0080;
    let ag = (ag + ((ag >> 8) & 0x00FF_00FF)) & 0xFF00_FF00;
    add_sat(rb | ag, src)
}

crate::simd::wide! {
    /// `over` for a row.
    pub fn over_row(dst: &mut [u32], src: &[u32]) {
        for (d, &s) in dst.iter_mut().zip(src) {
            *d = over_plain(*d, s);
        }
    }

    /// `over` for a row through coverage (`put_fast` where it is above 0):
    /// whole coverage scales by 256/256, none makes the source empty.
    fn over_cov_row(dst: &mut [u32], cov: &[f32], src: &[u32]) {
        for ((d, &k), &c) in dst.iter_mut().zip(cov).zip(src) {
            *d = over_plain(*d, scale_plain(c, cov_256(k)));
        }
    }

    /// A row of source pixels through coverage, for a blend after it.
    fn scale_cov_row(src: &mut [u32], cov: &[f32]) {
        for (c, &k) in src.iter_mut().zip(cov) {
            *c = scale_plain(*c, cov_256(k));
        }
    }
}

/// Coverage in 1/256 steps, as `put_fast` takes it.
#[inline(always)]
fn cov_256(k: f32) -> u32 {
    (k.max(0.0).min(1.0) * 256.0) as i32 as u32
}

/// `scale` for k up to 256, without its shortcut.
#[inline(always)]
fn scale_plain(p: u32, k: u32) -> u32 {
    let rb = ((p & 0x00FF_00FF).wrapping_mul(k) >> 8) & 0x00FF_00FF;
    let ag = ((p >> 8) & 0x00FF_00FF).wrapping_mul(k) & 0xFF00_FF00;
    rb | ag
}

/// `blend` for a row, in any mode.
pub fn blend_row(mode: u8, dst: &mut [u32], src: &[u32]) {
    match mode {
        B_NORMAL | B_LAYER => over_row(dst, src),
        B_MULTIPLY => multiply_row(dst, src),
        B_SCREEN => blend_row_int::<B_SCREEN>(dst, src),
        B_LIGHTEN => blend_row_int::<B_LIGHTEN>(dst, src),
        B_DARKEN => blend_row_int::<B_DARKEN>(dst, src),
        B_DIFFERENCE => blend_row_int::<B_DIFFERENCE>(dst, src),
        B_SUBTRACT => blend_row_int::<B_SUBTRACT>(dst, src),
        B_INVERT => blend_row_int::<B_INVERT>(dst, src),
        B_OVERLAY => blend_row_int::<B_OVERLAY>(dst, src),
        B_HARDLIGHT => blend_row_int::<B_HARDLIGHT>(dst, src),
        B_ADD => add_row(dst, src),
        _ => dst.iter_mut().zip(src).for_each(|(d, &s)| *d = blend(mode, *d, s)),
    }
}

crate::simd::wide! {
    fn add_row(dst: &mut [u32], src: &[u32]) {
        for (d, &s) in dst.iter_mut().zip(src) {
            *d = add_sat(*d, s);
        }
    }
}

/// `blend_row` for the modes `blend` works out in whole numbers.
fn blend_row_int<const MODE: u8>(dst: &mut [u32], src: &[u32]) {
    #[inline(always)]
    fn body<const MODE: u8>(dst: &mut [u32], src: &[u32]) {
        for (d, &s) in dst.iter_mut().zip(src) {
            let out = blend_int(MODE, *d, s);
            *d = if s >> 24 == 0 { *d } else { out };
        }
    }
    #[cfg(target_arch = "x86_64")]
    {
        #[target_feature(enable = "avx2")]
        unsafe fn avx2<const MODE: u8>(dst: &mut [u32], src: &[u32]) {
            body::<MODE>(dst, src)
        }
        if crate::simd::avx2() {
            // SAFETY: the CPU has AVX2
            return unsafe { avx2::<MODE>(dst, src) };
        }
    }
    body::<MODE>(dst, src)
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
        #[cfg(all(target_arch = "x86_64", target_feature = "sse4.1"))]
        // SAFETY: the target has SSE4.1
        B_MULTIPLY => unsafe { multiply_sse(d, s) },
        _ => {
            if s >> 24 == 0 {
                return d;
            }
            blend_int(mode, d, s)
        }
    }
}

/// `blend` in the modes it works out in whole numbers, for a source with
/// any alpha above 0.
#[inline(always)]
fn blend_int(mode: u8, d: u32, s: u32) -> u32 {
    let (sa, da) = ((s >> 24) as i32, (d >> 24) as i32);
    let ch = |sh: u32| blend_channel(mode, ((s >> sh) & 0xFF) as i32, ((d >> sh) & 0xFF) as i32, sa, da);
    let (r, g, b) = (ch(16), ch(8), ch(0));
    let a = if mode == B_INVERT { da as u32 } else { div_255(sa * 255 + da * 255 - sa * da) };
    (a << 24) | (r << 16) | (g << 8) | b
}

/// (n + 127) / 255 for n up to 255 * 255 (see the test)
#[inline(always)]
fn div_255(n: i32) -> u32 {
    let x = (n + 127) as u32;
    (x + 1 + (x >> 8)) >> 8
}

/// One color channel of `blend_int`.
#[inline(always)]
fn blend_channel(mode: u8, sc: i32, dc: i32, sa: i32, da: i32) -> u32 {
    let hard = |low: bool| if low { 2 * sc * dc } else { sa * da - 2 * (da - dc) * (sa - sc) };
    let both = match mode {
        B_MULTIPLY => sc * dc,
        B_SCREEN => sc * da + dc * sa - sc * dc,
        B_LIGHTEN => (sc * da).max(dc * sa),
        B_DARKEN => (sc * da).min(dc * sa),
        B_DIFFERENCE => (sc * da - dc * sa).abs(),
        B_SUBTRACT => (dc * sa - sc * da).max(0),
        B_INVERT => (da - dc) * sa,
        B_OVERLAY => hard(2 * dc <= da),
        B_HARDLIGHT => hard(2 * sc <= sa),
        _ => sc * da,
    };
    let n = if mode == B_INVERT { both + dc * (255 - sa) } else { both + sc * (255 - da) + dc * (255 - sa) };
    div_255(n.clamp(0, 255 * 255))
}

/// `blend` for multiply with the four channels in 32-bit lanes. Alpha
/// follows the same formula as the colors there: sa * da + sa * (255 - da)
/// + da * (255 - sa) is the alpha of every separable blend.
#[cfg(all(target_arch = "x86_64", target_feature = "sse4.1"))]
#[inline]
unsafe fn multiply_sse(d: u32, s: u32) -> u32 {
    use std::arch::x86_64::*;
    if s >> 24 == 0 {
        return d;
    }
    let sv = _mm_cvtepu8_epi32(_mm_cvtsi32_si128(s as i32));
    let dv = _mm_cvtepu8_epi32(_mm_cvtsi32_si128(d as i32));
    let k255 = _mm_set1_epi32(255);
    let sa = _mm_shuffle_epi32(sv, 0xFF);
    let da = _mm_shuffle_epi32(dv, 0xFF);
    // sc * dc + sc * (255 - da) + dc * (255 - sa)
    let n = _mm_add_epi32(
        _mm_mullo_epi32(sv, dv),
        _mm_add_epi32(_mm_mullo_epi32(sv, _mm_sub_epi32(k255, da)), _mm_mullo_epi32(dv, _mm_sub_epi32(k255, sa))),
    );
    let n = _mm_min_epi32(_mm_max_epi32(n, _mm_setzero_si128()), _mm_set1_epi32(255 * 255));
    // (n + 127) / 255, exactly (see the test)
    let x = _mm_add_epi32(n, _mm_set1_epi32(127));
    let q = _mm_srli_epi32(_mm_add_epi32(_mm_add_epi32(x, _mm_set1_epi32(1)), _mm_srli_epi32(x, 8)), 8);
    let w = _mm_packus_epi32(q, q);
    _mm_cvtsi128_si32(_mm_packus_epi16(w, w)) as u32
}

/// `blend` in multiply mode over a row: four pixels at a time with each
/// channel in its own 32-bit lanes (the arithmetic of `multiply_sse`).
pub fn multiply_row(dst: &mut [u32], src: &[u32]) {
    let n = dst.len().min(src.len());
    let mut i = 0;
    #[cfg(all(target_arch = "x86_64", target_feature = "sse4.1"))]
    // SAFETY: the target has SSE4.1; i + 4 <= n bounds every access
    unsafe {
        use std::arch::x86_64::*;
        let ff = _mm_set1_epi32(0xFF);
        while i + 4 <= n {
            let sp = _mm_loadu_si128(src.as_ptr().add(i) as *const __m128i);
            let dp = _mm_loadu_si128(dst.as_ptr().add(i) as *const __m128i);
            let (sa, da) = (_mm_srli_epi32(sp, 24), _mm_srli_epi32(dp, 24));
            let (isa, ida) = (_mm_sub_epi32(ff, sa), _mm_sub_epi32(ff, da));
            let mut out = _mm_setzero_si128();
            for j in 0..4 {
                let sh = _mm_cvtsi32_si128(8 * j);
                let sc = _mm_and_si128(_mm_srl_epi32(sp, sh), ff);
                let dc = _mm_and_si128(_mm_srl_epi32(dp, sh), ff);
                let n = _mm_add_epi32(_mm_mullo_epi32(sc, dc), _mm_add_epi32(_mm_mullo_epi32(sc, ida), _mm_mullo_epi32(dc, isa)));
                let n = _mm_min_epi32(_mm_max_epi32(n, _mm_setzero_si128()), _mm_set1_epi32(255 * 255));
                let x = _mm_add_epi32(n, _mm_set1_epi32(127));
                let q = _mm_srli_epi32(_mm_add_epi32(_mm_add_epi32(x, _mm_set1_epi32(1)), _mm_srli_epi32(x, 8)), 8);
                out = _mm_or_si128(out, _mm_sll_epi32(q, sh));
            }
            // a source with alpha 0 leaves the destination as it is
            let keep = _mm_cmpeq_epi32(sa, _mm_setzero_si128());
            let out = _mm_blendv_epi8(out, dp, keep);
            _mm_storeu_si128(dst.as_mut_ptr().add(i) as *mut __m128i, out);
            i += 4;
        }
    }
    for k in i..n {
        dst[k] = blend(B_MULTIPLY, dst[k], src[k]);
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

/// A smoothed bitmap drawn at half its size or less is sampled from a
/// box-filtered smaller copy (as Flash does with mipmaps); bilinear alone
/// skips source pixels there and the picture turns grainy. The copy is
/// made in `keep`; `inv` (device to source) is adjusted to it.
pub fn mip<'a>(bits: Bits<'a>, inv: Mat, smooth: bool, keep: &'a mut Vec<u32>) -> (Bits<'a>, Mat) {
    match mip_owned(&bits, &inv, smooth) {
        Some((px, w, h, inv)) => {
            *keep = px;
            (Bits { px: &keep[..], w, h }, inv)
        }
        None => (bits, inv),
    }
}

/// How many times `mip` halves a bitmap drawn with `inv`.
fn mip_steps(w: u32, h: u32, inv: &Mat, smooth: bool) -> u32 {
    let mut s = (inv.a * inv.d - inv.b * inv.c).abs().sqrt();
    if !smooth || !(s >= 2.0) {
        return 0;
    }
    let (mut w, mut h, mut n) = (w, h, 0);
    while s >= 2.0 && w >= 2 && h >= 2 {
        (w, h, n) = (w.div_ceil(2), h.div_ceil(2), n + 1);
        s /= 2.0;
    }
    n
}

/// `inv` for a smaller copy (nw x nh) of a w x h bitmap.
fn mip_inv((w, h): (u32, u32), (nw, nh): (u32, u32), inv: &Mat) -> Mat {
    let (fx, fy) = (nw as f64 / w as f64, nh as f64 / h as f64);
    Mat { a: inv.a * fx, c: inv.c * fx, tx: inv.tx * fx, b: inv.b * fy, d: inv.d * fy, ty: inv.ty * fy }
}

/// `mip`, the smaller copy returned (None: sample `bits` as it is).
pub fn mip_owned(bits: &Bits, inv: &Mat, smooth: bool) -> Option<(Vec<u32>, u32, u32, Mat)> {
    let n = mip_steps(bits.w, bits.h, inv, smooth);
    if n == 0 {
        return None;
    }
    let (mut cur, mut w, mut h) = halve(bits.px, bits.w, bits.h);
    for _ in 1..n {
        (cur, w, h) = halve(&cur, w, h);
    }
    Some((cur, w, h, mip_inv((bits.w, bits.h), (w, h), inv)))
}

/// `mip` for a library bitmap: its smaller copies are kept for the whole
/// run, as the bitmap itself is (a third of its size, all of them).
pub fn mip_kept_bytes() -> usize {
    KEPT.read().unwrap().values().map(|v| v.0.len() * 4).sum()
}

type Copies = rustc_hash::FxHashMap<(u16, u32), &'static (Vec<u32>, u32, u32)>;
static KEPT: std::sync::LazyLock<std::sync::RwLock<Copies>> = std::sync::LazyLock::new(Default::default);

pub fn mip_symbol(id: u16, bits: Bits<'static>, inv: Mat, smooth: bool) -> (Bits<'static>, Mat) {
    let n = mip_steps(bits.w, bits.h, &inv, smooth);
    if n == 0 {
        return (bits, inv);
    }
    let get = |n: u32| KEPT.read().unwrap().get(&(id, n)).copied();
    let found = get(n).unwrap_or_else(|| {
        let mut last: Option<&'static (Vec<u32>, u32, u32)> = None;
        for i in 1..=n {
            last = Some(get(i).unwrap_or_else(|| {
                let made = match last {
                    Some(l) => halve(&l.0, l.1, l.2),
                    None => halve(bits.px, bits.w, bits.h),
                };
                // (another thread may have made it meanwhile)
                *KEPT.write().unwrap().entry((id, i)).or_insert_with(|| Box::leak(Box::new(made)))
            }));
        }
        last.unwrap()
    });
    let inv = mip_inv((bits.w, bits.h), (found.1, found.2), &inv);
    (Bits { px: &found.0, w: found.1, h: found.2 }, inv)
}

/// A bitmap at half its size, rounded up: the rounded mean of each 2x2
/// pixels (the last column and row stand in for ones missing).
fn halve(src: &[u32], w: u32, h: u32) -> (Vec<u32>, u32, u32) {
    let (w, h) = (w as usize, h as usize);
    let (nw, nh) = (w.div_ceil(2), h.div_ceil(2));
    let mut out = vec![0u32; nw * nh];
    for y in 0..nh {
        let (y0, y1) = (2 * y, (2 * y + 1).min(h - 1));
        let (a, b) = (&src[y0 * w..][..w], &src[y1 * w..][..w]);
        let o = &mut out[y * nw..][..nw];
        halve_row(a, b, &mut o[..w / 2]);
        if w % 2 == 1 {
            halve_row(&[a[w - 1]; 2], &[b[w - 1]; 2], &mut o[w / 2..]);
        }
    }
    (out, nw as u32, nh as u32)
}

crate::simd::wide! {
    /// The rounded mean of each 2x2 pixels of two rows.
    fn halve_row(a: &[u32], b: &[u32], out: &mut [u32]) {
        let (a, b) = (a.as_chunks::<2>().0, b.as_chunks::<2>().0);
        for ((o, a), b) in out.iter_mut().zip(a).zip(b) {
            // two channels per word, 16 bits each
            let lo = |p: u32| p & 0x00FF_00FF;
            let hi = |p: u32| (p >> 8) & 0x00FF_00FF;
            let l = lo(a[0]) + lo(a[1]) + lo(b[0]) + lo(b[1]) + 0x0002_0002;
            let h = hi(a[0]) + hi(a[1]) + hi(b[0]) + hi(b[1]) + 0x0002_0002;
            *o = ((l >> 2) & 0x00FF_00FF) | (((h >> 2) & 0x00FF_00FF) << 8);
        }
    }
}

pub enum Paint<'a> {
    Solid(u32),
    Gradient { lut: Box<[u32; 256]>, inv: Mat, radial: bool, focal: f64, spread: u8 },
    /// `lanczos`: sampled with the Lanczos filter (render::lanczos), for an
    /// unsmoothed bitmap drawn enlarged
    Bitmap { bits: Bits<'a>, inv: Mat, repeat: bool, smooth: bool, lanczos: bool, cx: Cx },
    /// a bitmap shown smaller, averaged over what each pixel covers
    /// (render::shrink)
    Shrunk { bits: Bits<'a>, inv: Mat, repeat: bool, cx: Cx },
}

impl Paint<'_> {
    /// Fill `dst[x0..]` (one row at `y`) through the coverage values.
    /// `rows`: a new one for each drawing with this paint.
    pub fn span(&self, dst: &mut [u32], x0: i32, y: i32, cov: &[f32], blend_mode: u8, rows: &mut super::lanczos::Rows) {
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
            Paint::Shrunk { bits, inv, repeat, cx } => {
                if bits.w == 0 || bits.h == 0 {
                    return;
                }
                ROW.with(|row| {
                    let mut row = row.borrow_mut();
                    row.resize(cov.len(), 0);
                    super::shrink::row(bits, inv, *repeat, (x0, y), cov, &mut row);
                    paint_row(dst, cov, &row, cx.is_identity(), blend_mode, &cx.prepare());
                });
            }
            Paint::Bitmap { bits, inv, repeat, smooth, lanczos, cx } => {
                if bits.w == 0 || bits.h == 0 {
                    return;
                }
                let ident = cx.is_identity();
                let fast = ident && blend_mode == B_NORMAL;
                let normal = blend_mode == B_NORMAL;
                let xf = cx.prepare();
                let put = |d: &mut u32, c: u32, k: f32| {
                    if fast {
                        put_fast(d, c, k);
                        return;
                    }
                    let c = if ident { c } else { xf.apply(c) };
                    if normal {
                        put_fast(d, c, k);
                    } else {
                        put_slow(d, c, k, blend_mode);
                    }
                };
                let (u0, v0) = inv.apply(x0 as f64 + 0.5, y as f64 + 0.5);
                if *lanczos {
                    ROW.with(|row| {
                        let mut row = row.borrow_mut();
                        row.resize(cov.len(), 0);
                        rows.row(bits.px, bits.w, bits.h, (u0, v0), (inv.a, inv.b), *repeat, cov, &mut row);
                        paint_row(dst, cov, &row, ident, blend_mode, &xf);
                    });
                    return;
                }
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
                            paint_row(dst, cov, row, ident, blend_mode, &xf);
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
                        paint_row(dst, cov, &row, ident, blend_mode, &xf);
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

/// Paint one pixel over the destination through coverage `k`.
#[inline(always)]
fn put_fast(d: &mut u32, c: u32, k: f32) {
    if k >= 1.0 {
        *d = if c >= 0xFF00_0000 { c } else { over(*d, c) };
    } else {
        *d = over(*d, scale(c, (k * 256.0) as u32));
    }
}

/// Paint a row of source pixels through coverage, a color transform (unless
/// `ident`) and a blend, with the choices made once for the row.
#[inline(always)]
fn paint_row(dst: &mut [u32], cov: &[f32], src: &[u32], ident: bool, mode: u8, xf: &CxPrepared) {
    if ident && mode == B_NORMAL {
        over_cov_row(dst, cov, src);
        return;
    }
    // (erase and alpha change the destination where the source is empty)
    if mode != B_NORMAL && mode < B_ALPHA || mode >= B_OVERLAY {
        let mut buf = [0u32; 256];
        for ((dst, cov), src) in dst.chunks_mut(256).zip(cov.chunks(256)).zip(src.chunks(256)) {
            let s = &mut buf[..src.len()];
            if ident {
                s.copy_from_slice(src);
            } else {
                s.iter_mut().zip(src).for_each(|(o, &c)| *o = xf.apply(c));
            }
            scale_cov_row(s, cov);
            blend_row(mode, dst, s);
        }
        return;
    }
    #[cfg(all(target_arch = "x86_64", target_feature = "sse4.1"))]
    if mode == B_NORMAL && xf.alpha.is_none() {
        // SAFETY: the target has SSE4.1
        unsafe { paint_row_sse(dst, cov, src, Some(xf)) };
        return;
    }
    paint_row_scalar(dst, cov, src, ident, mode, xf);
}

/// Pixels painted one by one (the reference for `paint_row_sse`).
#[inline(always)]
fn paint_row_scalar(dst: &mut [u32], cov: &[f32], src: &[u32], ident: bool, mode: u8, xf: &CxPrepared) {
    let px = dst.iter_mut().zip(cov).zip(src);
    match (ident, mode == B_NORMAL) {
        (true, true) => px.for_each(|((d, &k), &c)| {
            if k > 0.0 {
                put_fast(d, c, k)
            }
        }),
        (false, true) => px.for_each(|((d, &k), &c)| {
            if k > 0.0 {
                put_fast(d, xf.apply(c), k)
            }
        }),
        _ => px.for_each(|((d, &k), &c)| {
            if k > 0.0 {
                put_slow(d, if ident { c } else { xf.apply(c) }, k, mode)
            }
        }),
    }
}

/// `paint_row` in normal blend mode, four fully covered pixels at a time
/// with each channel in its own 32-bit lanes: the color transform (if any,
/// and not alpha-only) and `over` with the same arithmetic as the scalar
/// code. Two facts let every pixel take one path: an unmultiply factor of
/// 65536 leaves a channel as it is (alpha 255), and (v * a + 127) / 255
/// gives v back for a = 255. Partly covered pixels go one by one.
#[cfg(all(target_arch = "x86_64", target_feature = "sse4.1"))]
#[inline(always)]
unsafe fn paint_row_sse(dst: &mut [u32], cov: &[f32], src: &[u32], xf: Option<&CxPrepared>) {
    use std::arch::x86_64::*;
    let n = dst.len().min(cov.len()).min(src.len());
    let ff = _mm_set1_epi32(0xFF);
    // (x + 1 + (x >> 8)) >> 8 = x / 255 for x up to 255 * 255 + 127
    let div255 = |x: __m128i| _mm_srli_epi32(_mm_add_epi32(_mm_add_epi32(x, _mm_set1_epi32(1)), _mm_srli_epi32(x, 8)), 8);
    let consts = xf.map(|x| {
        let cx = &x.cx;
        let m = |i: usize| _mm_set1_epi32(cx.mul[i]);
        let a = |i: usize| _mm_set1_epi32(cx.add[i]);
        ([m(2), m(1), m(0), m(3)], [a(2), a(1), a(0), a(3)])
    });
    let unmul = &crate::flash::bitmapdata::UNMUL;
    let mut i = 0;
    while i < n {
        if i + 4 <= n && cov[i] >= 1.0 && cov[i + 1] >= 1.0 && cov[i + 2] >= 1.0 && cov[i + 3] >= 1.0 {
            let sp = _mm_loadu_si128(src.as_ptr().add(i) as *const __m128i);
            // channels: blue, green, red, alpha
            let mut c = [_mm_and_si128(sp, ff), _mm_and_si128(_mm_srli_epi32(sp, 8), ff), _mm_and_si128(_mm_srli_epi32(sp, 16), ff), _mm_srli_epi32(sp, 24)];
            if let Some((mul, add)) = &consts {
                let k = |j: usize| {
                    let a = (src[i + j] >> 24) as usize;
                    if a == 255 { 65536 } else { unmul[a] as i32 }
                };
                let kv = _mm_set_epi32(k(3), k(2), k(1), k(0));
                for ch in &mut c[..3] {
                    let u = _mm_srli_epi32(_mm_add_epi32(_mm_mullo_epi32(*ch, kv), _mm_set1_epi32(0x8000)), 16);
                    *ch = _mm_min_epu32(u, ff);
                }
                for (j, ch) in c.iter_mut().enumerate() {
                    let t = _mm_add_epi32(_mm_srai_epi32(_mm_mullo_epi32(*ch, mul[j]), 8), add[j]);
                    *ch = _mm_min_epi32(_mm_max_epi32(t, _mm_setzero_si128()), ff);
                }
                let a = c[3];
                for ch in &mut c[..3] {
                    *ch = div255(_mm_add_epi32(_mm_mullo_epi32(*ch, a), _mm_set1_epi32(127)));
                }
            }
            // over: d * (255 - sa) / 255 rounded, plus the source, saturated
            let dp = _mm_loadu_si128(dst.as_ptr().add(i) as *const __m128i);
            let inv = _mm_sub_epi32(ff, c[3]);
            let mut out = _mm_setzero_si128();
            for (j, ch) in c.iter().enumerate() {
                let sh = _mm_cvtsi32_si128(8 * j as i32);
                let d = _mm_and_si128(_mm_srl_epi32(dp, sh), ff);
                let t = _mm_add_epi32(_mm_mullo_epi32(d, inv), _mm_set1_epi32(0x80));
                let t = _mm_srli_epi32(_mm_add_epi32(t, _mm_srli_epi32(t, 8)), 8);
                let v = _mm_min_epu32(_mm_add_epi32(t, *ch), ff);
                out = _mm_or_si128(out, _mm_sll_epi32(v, sh));
            }
            _mm_storeu_si128(dst.as_mut_ptr().add(i) as *mut __m128i, out);
            i += 4;
            continue;
        }
        let k = cov[i];
        if k > 0.0 {
            let c = match xf {
                Some(x) => x.apply(src[i]),
                None => src[i],
            };
            put_fast(&mut dst[i], c, k);
        }
        i += 1;
    }
}

/// Paint one pixel already color-transformed: coverage, then the blend.
#[inline(never)]
fn put_slow(d: &mut u32, c: u32, k: f32, mode: u8) {
    let s = if k >= 1.0 { c } else { scale(c, (k * 256.0) as u32) };
    *d = if mode == B_NORMAL { over(*d, s) } else { blend(mode, *d, s) };
}

#[inline(always)]
pub fn wrap(v: i64, n: u32, repeat: bool) -> u32 {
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
            let mut a = a;
            #[cfg(target_arch = "x86_64")]
            if crate::simd::avx2() {
                // in bounds: a..z holds only columns inside the bitmap
                let k = unsafe { bilerp_run(row, w, (su, 0), (du, 0), ty, &mut out[a as usize..z as usize]) } as i64;
                a += k;
                su += du * k;
            }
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
    if n > 0 {
        // u and v step linearly, so the pixels whose 2x2 samples lie inside
        // the bitmap form one run a..z: sample it without edge handling
        let inside = |i: i64| {
            let (x, y) = ((u + du * i - 0x8000) >> 16, (v + dv * i - 0x8000) >> 16);
            x >= 0 && x + 1 < w && y >= 0 && y + 1 < h
        };
        let (mut a, mut z) = (0i64, n);
        while a < n && !inside(a) {
            a += 1;
        }
        while z > a && !inside(z - 1) {
            z -= 1;
        }
        if z - a >= 8 {
            for i in (0..a).chain(z..n) {
                if cov[i as usize] > 0.0 {
                    out[i as usize] = sample_bilinear_fx(b, u + du * i, v + dv * i, repeat);
                }
            }
            let (mut su, mut sv) = (u + du * a - 0x8000, v + dv * a - 0x8000);
            let px = b.px.as_ptr();
            let mut a = a;
            #[cfg(target_arch = "x86_64")]
            if crate::simd::avx2() {
                // in bounds: a..z holds only samples inside the bitmap
                let k = unsafe { bilerp_run(px, w, (su, sv), (du, dv), 0, &mut out[a as usize..z as usize]) } as i64;
                a += k;
                su += du * k;
                sv += dv * k;
            }
            for o in &mut out[a as usize..z as usize] {
                let (x0, y0) = (su >> 16, sv >> 16);
                let (tx, ty) = (((su >> 8) & 0xFF) as u32, ((sv >> 8) & 0xFF) as u32);
                // in bounds: a..z holds only samples inside the bitmap
                *o = unsafe { bilerp(px.add((y0 * w + x0) as usize), w as usize, tx, ty) };
                su += du;
                sv += dv;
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

/// `bilerp` along a run of samples, two at a time: how many it made (all,
/// or all but one). The sample k is at (u, v) + k * (du, dv) in 16.16 fixed
/// point from the pixel `px`, `ty0` added to its place between two rows.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn bilerp_run(px: *const u32, w: i64, (mut u, mut v): (i64, i64), (du, dv): (i64, i64), ty0: u32, out: &mut [u32]) -> usize {
    use std::arch::x86_64::*;
    const ONES: u64 = 0x0001_0001_0001_0001;
    let (pairs, _) = out.as_chunks_mut::<2>();
    let n = pairs.len() * 2;
    // [left x (256 - t) | right x t] weights of a sample
    let weights = |t: u32| ((256 - t) as u64 * ONES, t as u64 * ONES);
    for o in pairs {
        let at = |u: i64, v: i64| (px.offset(((v >> 16) * w + (u >> 16)) as isize), ((u >> 8) & 0xFF) as u32, ((v >> 8) & 0xFF) as u32 + ty0);
        let ((p, tx, ty), (q, sx, sy)) = (at(u, v), at(u + du, v + dv));
        let two = |p: *const u32, q: *const u32| _mm256_cvtepu8_epi16(_mm_unpacklo_epi64(_mm_loadl_epi64(p as *const __m128i), _mm_loadl_epi64(q as *const __m128i)));
        let (top, bot) = (two(p, q), two(p.offset(w as isize), q.offset(w as isize)));
        let four = |a: (u64, u64), b: (u64, u64)| _mm256_set_epi64x(b.1 as i64, b.0 as i64, a.1 as i64, a.0 as i64);
        let wx = four(weights(tx), weights(sx));
        let (mt, mb) = (_mm256_mullo_epi16(top, wx), _mm256_mullo_epi16(bot, wx));
        // per sample: [top | bottom] = left + right, each at most 255 * 256
        let rows = _mm256_srli_epi16(_mm256_add_epi16(_mm256_unpacklo_epi64(mt, mb), _mm256_unpackhi_epi64(mt, mb)), 8);
        let m = _mm256_mullo_epi16(rows, four(weights(ty), weights(sy)));
        let r = _mm256_srli_epi16(_mm256_add_epi16(m, _mm256_unpackhi_epi64(m, m)), 8);
        let r = _mm256_packus_epi16(r, r);
        o[0] = _mm_cvtsi128_si32(_mm256_castsi256_si128(r)) as u32;
        o[1] = _mm_cvtsi128_si32(_mm256_extracti128_si256(r, 1)) as u32;
        u += 2 * du;
        v += 2 * dv;
    }
    n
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
    fn rows_match_pixels() {
        let mut rng = 0x1357_9BDFu32;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            rng
        };
        let over_ref = |d: u32, s: u32| {
            // `over` as first written: rounded per channel, then added
            let inv = 255 - (s >> 24);
            let ch = |sh: u32| (((((d >> sh) & 255) * inv * 2 + 255) / 510) + ((s >> sh) & 255)).min(255) << sh;
            ch(24) | ch(16) | ch(8) | ch(0)
        };
        for _ in 0..4000 {
            let n = (next() % 600) as usize;
            // premultiplied, plus some invalid pixels (color over alpha)
            let px = |r: u32, q: u32| match q % 6 { 0 | 1 => 0, 2 => r & 0x00FF_FFFF, 3 => r | 0xFF00_0000, 4 => r, _ => premul(r) };
            let src: Vec<u32> = (0..n).map(|_| px(next(), next())).collect();
            let dst: Vec<u32> = (0..n).map(|_| px(next(), next())).collect();
            let cov: Vec<f32> = (0..n).map(|_| match next() % 4 { 0 => 0.0, 1 => (next() % 100_000) as f32 / 99_000.0, _ => 1.0 }).collect();
            let mut a = dst.clone();
            over_row(&mut a, &src);
            for i in 0..n {
                assert_eq!(a[i], over(dst[i], src[i]), "{:08x} {:08x}", dst[i], src[i]);
                assert_eq!(a[i], over_ref(dst[i], src[i]), "{:08x} {:08x}", dst[i], src[i]);
            }
            for mode in 0..=13u8 {
                let mut a = dst.clone();
                blend_row(mode, &mut a, &src);
                let b: Vec<u32> = dst.iter().zip(&src).map(|(&d, &s)| blend(mode, d, s)).collect();
                assert_eq!(a, b, "mode {mode}");
            }
            for cx in [Cx::IDENTITY, Cx { mul: [256, 256, 256, 90], add: [0; 4] }, Cx { mul: [200, 180, 150, 256], add: [10, 0, -5, 0] }] {
                let xf = cx.prepare();
                let mode = (next() % 14) as u8;
                let (mut a, mut b) = (dst.clone(), dst.clone());
                paint_row(&mut a, &cov, &src, cx.is_identity(), mode, &xf);
                paint_row_scalar(&mut b, &cov, &src, cx.is_identity(), mode, &xf);
                assert_eq!(a, b, "mode {mode} {cx:?}");
            }
        }
    }

    #[test]
    fn bilinear_rows_match_samples() {
        let mut rng = 0x7654_3211u32;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            rng
        };
        for _ in 0..3000 {
            let (w, h) = (2 + next() % 40, 2 + next() % 20);
            let px: Vec<u32> = (0..w * h).map(|_| next()).collect();
            let b = Bits { px: &px, w, h };
            let n = (next() % 70) as usize;
            let cov = vec![1.0f32; n];
            let r = |m: u32, x: u32| (x % (2 * m)) as i64 - m as i64;
            let (u, v) = (r(w << 16, next()), r(h << 16, next()));
            let (du, dv) = (r(90_000, next()), if next() % 2 == 0 { 0 } else { r(60_000, next()) });
            let repeat = next() % 2 == 0;
            let mut out = vec![0u32; n];
            bilinear_row(&b, u, v, du, dv, repeat, &cov, &mut out);
            for (i, &o) in out.iter().enumerate() {
                assert_eq!(o, sample_bilinear_fx(&b, u + du * i as i64, v + dv * i as i64, repeat), "{i}");
            }
        }
    }

    #[test]
    fn halving_takes_the_mean_of_four() {
        for (w, h) in [(2u32, 2u32), (7, 5), (40, 31), (33, 2)] {
            let px: Vec<u32> = (0..w * h).map(|i| i.wrapping_mul(2_654_435_761)).collect();
            let (out, nw, nh) = halve(&px, w, h);
            assert_eq!((nw, nh), (w.div_ceil(2), h.div_ceil(2)));
            for y in 0..nh {
                for x in 0..nw {
                    let p = |x: u32, y: u32| px[(y.min(h - 1) * w + x.min(w - 1)) as usize];
                    let q = [p(2 * x, 2 * y), p(2 * x + 1, 2 * y), p(2 * x, 2 * y + 1), p(2 * x + 1, 2 * y + 1)];
                    let mut c = 0u32;
                    for sh in [0, 8, 16, 24] {
                        c |= ((q.iter().map(|p| (p >> sh) & 0xff).sum::<u32>() + 2) / 4) << sh;
                    }
                    assert_eq!(out[(y * nw + x) as usize], c);
                }
            }
        }
    }

    #[test]
    fn multiply_row_matches_blend() {
        let mut rng = 0x2545_F491u32;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            rng
        };
        for _ in 0..5000 {
            let n = (next() % 23) as usize;
            // premultiplied, plus some invalid pixels (color over alpha)
            let px = |r: u32| match r % 5 { 0 => 0, 1 => r & 0x00FF_FFFF, 2 => premul(r | 0xFF00_0000), _ => premul(r) };
            let src: Vec<u32> = (0..n).map(|_| px(next())).collect();
            let dst: Vec<u32> = (0..n).map(|_| px(next())).collect();
            let mut a = dst.clone();
            multiply_row(&mut a, &src);
            let b: Vec<u32> = dst.iter().zip(&src).map(|(&d, &s)| blend_float(B_MULTIPLY, d, s)).collect();
            assert_eq!(a, b);
        }
    }

    #[test]
    fn paint_row_matches_scalar() {
        let mut rng = 0x9E37_79B9u32;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            rng
        };
        let cxs = [
            Cx::IDENTITY,
            Cx { mul: [200, 180, 150, 256], add: [10, 0, -5, 0] },
            Cx { mul: [-256, 300, 0, 200], add: [255, -30, 7, -20] },
            Cx { mul: [256, 256, 256, 256], add: [0, 0, 0, 40] },
            Cx { mul: [65536, 1, 257, 255], add: [-65536, 65536, 0, 3] },
        ];
        for cx in &cxs {
            let xf = cx.prepare();
            for _ in 0..2000 {
                let n = (next() % 40) as usize;
                // premultiplied pixels, many opaque or empty, as in real art
                let px = |r: u32| match r % 4 {
                    0 => 0,
                    1 => premul(r | 0xFF00_0000),
                    _ => premul(r),
                };
                let src: Vec<u32> = (0..n).map(|_| px(next())).collect();
                let dst0: Vec<u32> = (0..n).map(|_| px(next())).collect();
                let cov: Vec<f32> = (0..n).map(|_| match next() % 4 { 0 => 0.0, 1 => (next() % 256) as f32 / 256.0, _ => 1.0 }).collect();
                let (mut a, mut b) = (dst0.clone(), dst0.clone());
                paint_row(&mut a, &cov, &src, cx.is_identity(), B_NORMAL, &xf);
                paint_row_scalar(&mut b, &cov, &src, cx.is_identity(), B_NORMAL, &xf);
                assert_eq!(a, b, "{cx:?}");
            }
        }
    }

    #[test]
    fn cx_apply_matches_reference() {
        // every premultiplied pixel shape (alpha, one channel value) under
        // transforms with negative, large and fractional terms
        let cxs = [
            Cx { mul: [200, 180, 150, 256], add: [10, 0, -5, 0] },
            Cx { mul: [256, 256, 256, 128], add: [0, 0, 0, 40] },
            Cx { mul: [-256, 300, 0, 200], add: [255, -30, 7, -20] },
            Cx { mul: [65536, 1, 257, 255], add: [-65536, 65536, 0, 3] },
            Cx { mul: [77, 151, 28, 256], add: [0, 0, 0, 0] },
        ];
        for cx in &cxs {
            for a in 0..256u32 {
                for v in 0..=a {
                    for p in [(a << 24) | (v << 16) | ((a - v) << 8) | (v / 2), (a << 24) | (v << 8) | v, (a << 24) | (v << 16)] {
                        assert_eq!(cx.apply(p), cx.apply_scalar(p), "{cx:?} {p:08x}");
                    }
                }
            }
        }
        // (x + 1 + (x >> 8)) >> 8 divides by 255 over the whole range used
        // (255 * 255 + 127 at most, in multiply)
        for x in 0..=255 * 255 + 127u32 {
            assert_eq!((x + 1 + (x >> 8)) >> 8, x / 255, "{x}");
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
        // GCCS_BENCH_ROT=radians turns the source; GCCS_BENCH_CX tints it
        let r: f64 = std::env::var("GCCS_BENCH_ROT").ok().and_then(|v| v.parse().ok()).unwrap_or(0.0);
        let inv = Mat { a: k * r.cos(), b: k * r.sin(), c: -k * r.sin(), d: k * r.cos(), tx: 300.0, ty: 0.0 };
        let smooth = std::env::var_os("NOSMOOTH").is_none();
        let cx = if std::env::var_os("GCCS_BENCH_CX").is_some() { Cx { mul: [200, 180, 150, 256], add: [10, 0, -5, 0] } } else { Cx::IDENTITY };
        let p = Paint::Bitmap { bits, inv, repeat: false, smooth, lanczos: false, cx };
        let mut dst = vec![0xFF00_0000u32; 1088];
        let cov = vec![1.0f32; 1088];
        let t = std::time::Instant::now();
        for y in 0..612 {
            p.span(&mut dst, 0, y, &cov, B_NORMAL, &mut Default::default());
        }
        eprintln!("bitmap span: {:.2} ns/px", t.elapsed().as_secs_f64() * 1e9 / (1088.0 * 612.0));
        let Paint::Bitmap { bits, .. } = &p else { return };
        let t = std::time::Instant::now();
        let fx = |v: f64| (v * 65536.0) as i64;
        for y in 0..612 {
            bilinear_row(bits, 0, fx(y as f64 * k), fx(k), 0, false, &cov, &mut dst);
        }
        eprintln!("bilinear samples only: {:.2} ns/px ({:x})", t.elapsed().as_secs_f64() * 1e9 / (1088.0 * 612.0), dst[5]);
        let t = std::time::Instant::now();
        let (du, dv) = (fx(k * r.cos()), fx(k * r.sin()));
        for y in 0..612 {
            let (u, v) = inv.apply(0.5, y as f64 + 0.5);
            bilinear_row(bits, fx(u), fx(v), du, dv, false, &cov, &mut dst);
        }
        eprintln!("bilinear samples, turned: {:.2} ns/px ({:x})", t.elapsed().as_secs_f64() * 1e9 / (1088.0 * 612.0), dst[5]);
    }
}

