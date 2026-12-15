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
    [(p >> 24) as f32, ((p >> 16) & 255) as f32, ((p >> 8) & 255) as f32, (p & 255) as f32]
}

#[inline(always)]
fn pack(c: [f32; 4]) -> u32 {
    let a = c[0].round().clamp(0.0, 255.0);
    let ch = |v: f32| v.round().clamp(0.0, a) as u32;
    ((a as u32) << 24) | (ch(c[1]) << 16) | (ch(c[2]) << 8) | ch(c[3])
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
        for (acc, &p) in tmp.iter_mut().zip(&r[lo..=hi]) {
            if p == 0 {
                continue;
            }
            let c = unpack(p);
            for ch in 0..4 {
                acc[ch] += wt * c[ch];
            }
        }
    }
    for (k, o) in out.iter_mut().enumerate() {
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
