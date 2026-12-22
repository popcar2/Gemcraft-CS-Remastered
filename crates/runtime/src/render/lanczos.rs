//! Lanczos-3 enlarging of bitmaps the game draws unsmoothed ("Apply
//! Lanczos filter" in the Remaster Options).
//!
//! At the original 1088x612 such bitmaps were copied pixel for pixel, so
//! "unsmoothed" made no difference; at a larger output each logical pixel
//! became a visible square. With the option on, high-resolution copies are
//! made from logical pixels with this filter, and unsmoothed bitmaps drawn
//! enlarged are sampled with it.
//!
//! Pixels are premultiplied ARGB; results are clamped so that no color
//! channel exceeds alpha (the filter's lobes would otherwise make invalid
//! premultiplied colors next to hard edges).

/// Taps per axis (the kernel reaches 3 pixels each way).
pub const TAPS: usize = 6;
const A: f32 = 3.0;

/// Whether the option is on (read once per drawing by its callers).
pub fn enabled() -> bool {
    crate::settings::lanczos()
}

/// An enlargement worth filtering: more than this many device pixels per
/// source pixel along both axes (a copy at its own size stays a copy).
pub const MIN_SCALE: f64 = 1.05;

fn kernel(x: f32) -> f32 {
    let x = x.abs();
    if x < 1e-6 {
        return 1.0;
    }
    if x >= A {
        return 0.0;
    }
    let p = std::f32::consts::PI * x;
    A * p.sin() * (p / A).sin() / (p * p)
}

/// Weights of the taps around source position `c` (pixel centers at whole
/// numbers): the first tap's index and the normalized weights.
#[inline]
fn weights(c: f64) -> (i64, [f32; TAPS]) {
    let base = c.floor() as i64 - 2;
    let f = (c - c.floor()) as f32;
    let mut w = [0.0f32; TAPS];
    let mut sum = 0.0;
    for (t, w) in w.iter_mut().enumerate() {
        *w = kernel(f + 2.0 - t as f32);
        sum += *w;
    }
    for w in &mut w {
        *w /= sum;
    }
    (base, w)
}

#[inline]
fn place(i: i64, n: u32, wrap: bool) -> u32 {
    if wrap {
        i.rem_euclid(n as i64) as u32
    } else {
        i.clamp(0, n as i64 - 1) as u32
    }
}

/// One axis of an enlargement: for each output index, its source taps.
pub struct Axis {
    idx: Vec<[u32; TAPS]>,
    w: Vec<[f32; TAPS]>,
    /// smallest and largest source index used
    pub lo: u32,
    pub hi: u32,
}

impl Axis {
    /// Output indices o0..o1 of a copy with `scale` output pixels per
    /// source pixel, over `n` source pixels.
    pub fn new(o0: i32, o1: i32, scale: f64, n: u32, wrap: bool) -> Axis {
        let len = (o1 - o0).max(0) as usize;
        let (mut idx, mut w) = (Vec::with_capacity(len), Vec::with_capacity(len));
        let (mut lo, mut hi) = (u32::MAX, 0);
        for o in o0..o1 {
            let (base, ws) = weights((o as f64 + 0.5) / scale - 0.5);
            let mut ix = [0u32; TAPS];
            for (t, ix) in ix.iter_mut().enumerate() {
                *ix = place(base + t as i64, n, wrap);
                lo = lo.min(*ix);
                hi = hi.max(*ix);
            }
            idx.push(ix);
            w.push(ws);
        }
        Axis { idx, w, lo: lo.min(hi), hi }
    }

    /// The taps of output index `o0 + k`.
    pub fn taps(&self, k: usize) -> (&[u32; TAPS], &[f32; TAPS]) {
        (&self.idx[k], &self.w[k])
    }
}

#[inline(always)]
fn unpack(p: u32) -> [f32; 4] {
    // (blue, green, red, alpha: the order of the bytes)
    p.to_le_bytes().map(|b| b as f32)
}

#[inline(always)]
fn pack(c: [f32; 4]) -> u32 {
    let a = c[3].round().clamp(0.0, 255.0);
    let ch = |v: f32| v.round().clamp(0.0, a) as u32;
    ((a as u32) << 24) | (ch(c[2]) << 16) | (ch(c[1]) << 8) | ch(c[0])
}

crate::simd::wide! {
    /// acc += wt * the channels of `px`. (An empty pixel adds a zero, which
    /// changes no sum: none is ever -0.)
    fn add_row(acc: &mut [[f32; 4]], px: &[u32], wt: f32) {
        for (acc, p) in acc.iter_mut().zip(px) {
            let b = p.to_le_bytes();
            for ch in 0..4 {
                acc[ch] += wt * b[ch] as i32 as f32;
            }
        }
    }
}

/// The output pixels of `row` from the weighted source columns `tmp`
/// (column `lo` first), two at a time: how many it made (all, or all but
/// one). The same sums in the same order as one at a time.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn across_avx2(tmp: &[[f32; 4]], lo: usize, xs: &Axis, out: &mut [u32]) -> usize {
    use std::arch::x86_64::*;
    let (pairs, _) = out.as_chunks_mut::<2>();
    let n = pairs.len() * 2;
    let (zero, half, top) = (_mm256_setzero_ps(), _mm256_set1_ps(0.5), _mm256_set1_ps(255.0));
    for (k, o) in pairs.iter_mut().enumerate() {
        let ((ia, wa), (ib, wb)) = (xs.taps(2 * k), xs.taps(2 * k + 1));
        let mut c = zero;
        for t in 0..TAPS {
            let col = |i: u32| _mm_loadu_ps(tmp[i as usize - lo].as_ptr());
            let s = _mm256_insertf128_ps(_mm256_castps128_ps256(col(ia[t])), col(ib[t]), 1);
            let w = _mm256_insertf128_ps(_mm256_castps128_ps256(_mm_set1_ps(wa[t])), _mm_set1_ps(wb[t]), 1);
            c = _mm256_add_ps(c, _mm256_mul_ps(w, s));
        }
        // each channel within 0..=255, then rounded, halves up (as `round`
        // does above 0): the part cut off tells
        let c = _mm256_min_ps(_mm256_max_ps(c, zero), top);
        let whole = _mm256_cvttps_epi32(c);
        let up = _mm256_cmp_ps(_mm256_sub_ps(c, _mm256_cvtepi32_ps(whole)), half, _CMP_GE_OQ);
        let v = _mm256_sub_epi32(whole, _mm256_castps_si256(up));
        // no color above alpha
        let v = _mm256_min_epi32(v, _mm256_shuffle_epi32(v, 0xFF));
        let p = _mm256_packus_epi32(v, v);
        let p = _mm256_packus_epi16(p, p);
        o[0] = _mm_cvtsi128_si32(_mm256_castsi256_si128(p)) as u32;
        o[1] = _mm_cvtsi128_si32(_mm256_extracti128_si256(p, 1)) as u32;
    }
    n
}

/// One output row: the source rows of its taps (`rows[t]` with weight
/// `wy[t]`), enlarged across by `xs`; `out[k]` is output column k of `xs`.
/// `tmp` is scratch space.
pub fn row(rows: [&[u32]; TAPS], wy: &[f32; TAPS], xs: &Axis, tmp: &mut Vec<[f32; 4]>, out: &mut [u32]) {
    let (lo, hi) = (xs.lo as usize, xs.hi as usize);
    tmp.clear();
    tmp.resize(hi + 1 - lo, [0.0; 4]);
    for (t, (r, &wt)) in rows.iter().zip(wy).enumerate() {
        if wt == 0.0 {
            continue;
        }
        // rows repeated at an edge: weigh once
        if rows[..t].iter().any(|p| std::ptr::eq(p.as_ptr(), r.as_ptr())) {
            continue;
        }
        let wt: f32 = rows.iter().zip(wy).filter(|(p, _)| std::ptr::eq(p.as_ptr(), r.as_ptr())).map(|(_, w)| *w).sum();
        add_row(tmp, &r[lo..=hi], wt);
    }
    let mut done = 0;
    #[cfg(target_arch = "x86_64")]
    if crate::simd::avx2() {
        // SAFETY: the CPU has AVX2
        done = unsafe { across_avx2(tmp, lo, xs, out) };
    }
    across(tmp, lo, xs, out, done);
}

/// The output pixels of `row` from the `from`th on, one at a time.
fn across(tmp: &[[f32; 4]], lo: usize, xs: &Axis, out: &mut [u32], from: usize) {
    for (k, o) in out.iter_mut().enumerate().skip(from) {
        let (ix, w) = xs.taps(k);
        let mut c = [0.0f32; 4];
        for t in 0..TAPS {
            let s = tmp[ix[t] as usize - lo];
            for ch in 0..4 {
                c[ch] += w[t] * s[ch];
            }
        }
        *o = pack(c);
    }
}

/// An enlargement of a `w` x `h` source to output columns i0..i1 and rows
/// j0..j1 (`scale` output pixels per source pixel each way).
pub struct Plan {
    xs: Axis,
    ys: Axis,
    j0: i32,
}

impl Plan {
    pub fn new((w, h): (u32, u32), (sx, sy): (f64, f64), (i0, i1): (i32, i32), (j0, j1): (i32, i32)) -> Plan {
        Plan { xs: Axis::new(i0, i1, sx, w, false), ys: Axis::new(j0, j1, sy, h, false), j0 }
    }

    /// The source rows the output reads (first, last).
    pub fn rows(&self) -> (u32, u32) {
        (self.ys.lo, self.ys.hi)
    }

    /// Output row j (its columns i0..i1) from source rows `src(y)`.
    pub fn out_row<'a>(&self, j: i32, src: impl Fn(u32) -> &'a [u32], tmp: &mut Vec<[f32; 4]>, out: &mut [u32]) {
        let (iy, wy) = self.ys.taps((j - self.j0) as usize);
        row(iy.map(src), wy, &self.xs, tmp, out);
    }
}

/// The color at source position (u, v) (pixel centers at .5), as `row`
/// computes it: for drawings sampling one pixel at a time.
pub fn sample(px: &[u32], w: u32, h: u32, u: f64, v: f64, wrap: bool) -> u32 {
    let (bx, wx) = weights(u - 0.5);
    let (by, wy) = weights(v - 0.5);
    let mut c = [0.0f32; 4];
    for (ty, &wyt) in wy.iter().enumerate() {
        let y = place(by + ty as i64, h, wrap) as usize * w as usize;
        let mut r = [0.0f32; 4];
        for (tx, &wxt) in wx.iter().enumerate() {
            let p = px[y + place(bx + tx as i64, w, wrap) as usize];
            if p == 0 {
                continue;
            }
            let s = unpack(p);
            for ch in 0..4 {
                r[ch] += wxt * s[ch];
            }
        }
        for ch in 0..4 {
            c[ch] += wyt * r[ch];
        }
    }
    pack(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enlarged(px: &[u32], (w, h): (u32, u32), s: f64, (ow, oh): (i32, i32)) -> Vec<u32> {
        let plan = Plan::new((w, h), (s, s), (0, ow), (0, oh));
        let mut out = vec![0u32; (ow * oh) as usize];
        let mut tmp = Vec::new();
        for (j, o) in out.chunks_mut(ow as usize).enumerate() {
            plan.out_row(j as i32, |y| &px[y as usize * w as usize..][..w as usize], &mut tmp, o);
        }
        out
    }

    #[test]
    fn flat_stays_flat() {
        let px = vec![0x8040_2010u32; 16 * 16];
        let out = enlarged(&px, (16, 16), 37.0 / 16.0, (37, 37));
        assert!(out.iter().all(|&p| p == 0x8040_2010));
        assert_eq!(sample(&px, 16, 16, 3.3, 9.7, false), 0x8040_2010);
        assert_eq!(sample(&px, 16, 16, 0.1, 15.9, true), 0x8040_2010);
    }

    #[test]
    fn two_at_a_time_match_one() {
        let mut r = 0x1234_5679u32;
        let mut next = || {
            r ^= r << 13;
            r ^= r >> 17;
            r ^= r << 5;
            r
        };
        for _ in 0..400 {
            let w = 1 + next() % 50;
            let s = 1.05 + (next() % 1000) as f64 / 300.0;
            let n = (w as f64 * s) as i32;
            let xs = Axis::new(0, n, s, w, false);
            // sums as they come, and ones on and next to a half
            let tmp: Vec<[f32; 4]> = (0..w).map(|_| std::array::from_fn(|_| match next() % 3 {
                0 => (next() % 300) as f32 - 20.0,
                1 => (next() % 256) as f32 + 0.5,
                _ => next() as f32 / 1.6e7 - 5.0,
            })).collect();
            let lo = xs.lo as usize;
            let tmp = &tmp[lo..];
            let (mut a, mut b) = (vec![0u32; n as usize], vec![0u32; n as usize]);
            across(tmp, lo, &xs, &mut b, 0);
            #[cfg(target_arch = "x86_64")]
            let done = if crate::simd::avx2() { unsafe { across_avx2(tmp, lo, &xs, &mut a) } } else { 0 };
            #[cfg(not(target_arch = "x86_64"))]
            let done = 0;
            across(tmp, lo, &xs, &mut a, done);
            assert_eq!(a, b);
        }
        for v in [0.49999997f32, 0.5, 1.5, 2.5, 254.49998, 254.5, 255.4, -0.3, 0.0] {
            let xs = Axis { idx: vec![[0; TAPS]; 2], w: vec![[1.0, 0.0, 0.0, 0.0, 0.0, 0.0]; 2], lo: 0, hi: 0 };
            let (mut a, mut b) = ([0u32; 2], [0u32; 2]);
            across(&[[v, 1.0, 2.0, 255.0]], 0, &xs, &mut a, 0);
            #[cfg(target_arch = "x86_64")]
            if crate::simd::avx2() {
                unsafe { across_avx2(&[[v, 1.0, 2.0, 255.0]], 0, &xs, &mut b) };
                assert_eq!(a, b, "{v}");
            }
        }
    }

    #[test]
    fn row_matches_sample() {
        let px: Vec<u32> = (0..20 * 12u32).map(|i| {
            let a = (i * 37 % 256) as u32;
            (a << 24) | ((a * (i % 7) / 7) << 16) | ((a / 2) << 8) | (a / 3)
        }).collect();
        let s = 2.353;
        let (ow, oh) = ((20.0 * s) as i32, (12.0 * s) as i32);
        let out = enlarged(&px, (20, 12), s, (ow, oh));
        for j in 0..oh {
            for i in 0..ow {
                let want = sample(&px, 20, 12, (i as f64 + 0.5) / s, (j as f64 + 0.5) / s, false);
                let got = out[(j * ow + i) as usize];
                for sh in [0, 8, 16, 24] {
                    let d = ((want >> sh) & 255) as i32 - ((got >> sh) & 255) as i32;
                    assert!(d.abs() <= 1, "({i},{j}) {want:08x} {got:08x}");
                }
                assert!(got >> 24 >= (got >> 16) & 255 && got >> 24 >= got & 255);
            }
        }
    }
}
