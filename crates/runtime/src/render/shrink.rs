//! Showing bitmaps smaller than they are.
//!
//! High-resolution copies are made for the largest screen (see
//! crate::screen), so in a window they have more pixels than are shown.
//! Taking one of them for each pixel of the window, as Flash does with a
//! bitmap that is not smoothed, drops thin lines: letters in tooltips lost
//! strokes, other ones at each place the tooltip was moved to. Every pixel
//! shows the mean of what it covers instead.
//!
//! At the game's own size or smaller the copies are not used at all: the
//! bitmap's logical pixels are what Flash shows there.

use super::paint::{wrap, Bits};
use crate::flash::geom::Mat;

/// PixelSnapping.ALWAYS as Bitmaps store it.
pub const ALWAYS: u8 = 2;

/// The output is not larger than the stage: logical pixels are drawn, not
/// high-resolution copies.
pub fn plain(scale: f64) -> bool {
    scale <= 1.001
}

/// Whether a bitmap with `k` pixels per logical one is averaged where it is
/// shown smaller, in an output `scale` times the stage: when it is not the
/// game that shrinks it, but its copy or the output.
pub fn wanted(k: (f64, f64), scale: f64) -> bool {
    k != (1.0, 1.0) || scale < 0.999
}

/// Whether a bitmap sampled through `inv` (output to bitmap) is shown
/// smaller, by enough to matter.
pub fn shrinks(inv: &Mat) -> bool {
    (inv.a * inv.d - inv.b * inv.c).abs() > 1.05 * 1.05
}

/// The whole-pixel rectangle (x0, y0, x1, y1) for a `w` x `h` bitmap drawn
/// with `m`; None if it is turned or mirrored.
pub fn on_pixels(m: &Mat, w: f64, h: f64) -> Option<(f64, f64, f64, f64)> {
    use super::textfit::whole;
    if m.b != 0.0 || m.c != 0.0 || !(m.a > 0.0 && m.d > 0.0) {
        return None;
    }
    let (x0, y0) = (whole(m.tx), whole(m.ty));
    Some((x0, y0, whole(m.tx + m.a * w).max(x0 + 1.0), whole(m.ty + m.d * h).max(y0 + 1.0)))
}

/// Most source pixels averaged each way.
const MOST: f64 = 12.0;

/// The source pixels from `c - f / 2` to `c + f / 2` with how much of each
/// is inside.
fn taps(c: f64, f: f64, out: &mut Vec<(i64, f32)>) {
    let (a, b) = (c - 0.5 * f, c + 0.5 * f);
    out.clear();
    out.extend((a.floor() as i64..b.ceil() as i64).map(|i| (i, ((b.min(i as f64 + 1.0) - a.max(i as f64)) / f) as f32)));
}

/// out[i]: the mean of the source around output pixel (x0 + i, y), where
/// cov[i] > 0.
pub fn row(bits: &Bits, inv: &Mat, repeat: bool, (x0, y): (i32, i32), cov: &[f32], out: &mut [u32]) {
    let (fx, fy) = ((inv.a.abs() + inv.c.abs()).clamp(1.0, MOST), (inv.b.abs() + inv.d.abs()).clamp(1.0, MOST));
    let (mut tx, mut ty) = (Vec::with_capacity(16), Vec::with_capacity(16));
    for (i, (o, &k)) in out.iter_mut().zip(cov).enumerate() {
        if k <= 0.0 {
            continue;
        }
        let (u, v) = inv.apply((x0 + i as i32) as f64 + 0.5, y as f64 + 0.5);
        if ty.is_empty() || inv.b != 0.0 {
            taps(v, fy, &mut ty);
        }
        taps(u, fx, &mut tx);
        let mut c = [0.0f32; 4];
        for &(j, wy) in &ty {
            let at = wrap(j, bits.h, repeat) as usize * bits.w as usize;
            for &(i, wx) in &tx {
                let p = bits.px[at + wrap(i, bits.w, repeat) as usize].to_le_bytes();
                for ch in 0..4 {
                    c[ch] += wx * wy * p[ch] as f32;
                }
            }
        }
        // (all channels round the same way: no color ends up above alpha)
        *o = u32::from_le_bytes(c.map(|v| (v + 0.5) as u8));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_source_pixel_counts() {
        // one white column in five, shown at 1 / 2.5
        let px: Vec<u32> = (0..50 * 5).map(|i| if i % 5 == 2 { 0xFFFF_FFFF } else { 0 }).collect();
        let inv = Mat { a: 2.5, b: 0.0, c: 0.0, d: 2.5, tx: 0.0, ty: 0.0 };
        let mut out = [0u32; 20];
        row(&Bits { px: &px, w: 50, h: 5 }, &inv, false, (0, 0), &[1.0; 20], &mut out);
        let sum: u32 = out.iter().map(|p| p >> 24).sum();
        assert!((sum as f64 - 255.0 * 10.0 / 2.5).abs() <= 20.0, "{sum}");
        // each column is half in one pixel and half in the next
        assert!(out.iter().all(|p| p >> 24 == 51), "{out:x?}");
    }

    #[test]
    fn a_plain_color_stays_as_it_is() {
        let px = [0x8040_2010u32; 64];
        let inv = Mat { a: 1.7, b: 0.4, c: -0.4, d: 1.7, tx: 1.3, ty: 0.2 };
        let mut out = [0u32; 6];
        row(&Bits { px: &px, w: 8, h: 8 }, &inv, false, (0, 1), &[1.0; 6], &mut out);
        assert_eq!(out, [0x8040_2010; 6]);
    }

    #[test]
    fn snapped_bitmaps_side_by_side_leave_no_gap() {
        for i in 0..40 {
            let m = Mat { a: 0.75, b: 0.0, c: 0.0, d: 0.75, tx: i as f64 * 0.33, ty: 0.0 };
            let next = Mat { tx: m.tx + 0.75 * 101.0, ..m };
            assert_eq!(on_pixels(&m, 101.0, 9.0).unwrap().2, on_pixels(&next, 101.0, 9.0).unwrap().0);
        }
    }
}
