//! Bitmap filters on premultiplied layers: Blur, Glow, DropShadow, Bevel and
//! ColorMatrix. Blur is Flash's fractional box blur, repeated per quality
//! pass, with its rounding (from Ruffle's implementation).

use crate::flash::bitmapdata::{premul, unmul};
use crate::flash::filters::{kind_of, Kind};
use crate::gc::Val;
use crate::object::ObjKind;

#[derive(Clone, Debug)]
pub enum Filter {
    Blur { bx: f64, by: f64, q: u32 },
    /// color: straight ARGB with the filter's alpha; offset applies to the blur
    Shadow { color: u32, bx: f64, by: f64, strength: f64, q: u32, inner: bool, knockout: bool, composite: bool, dx: f64, dy: f64 },
    Bevel { hi: u32, sh: u32, bx: f64, by: f64, strength: f64, q: u32, kind: u8, knockout: bool, dx: f64, dy: f64 },
    Matrix([f32; 20]),
}

fn num(v: Val) -> f64 {
    crate::conv::to_number(v).unwrap_or(0.0)
}

fn color_alpha(c: Val, a: Val) -> u32 {
    let rgb = crate::conv::to_uint32(c).unwrap_or(0) & 0xFF_FFFF;
    let al = (num(a).clamp(0.0, 1.0) * 255.0).round() as u32;
    (al << 24) | rgb
}

fn quality(v: Val) -> u32 {
    (num(v) as i64).clamp(0, 15) as u32
}

fn truthy(v: Val) -> bool {
    crate::conv::to_bool(v)
}

/// A filter object's parameters (slots in constructor order, see flash::filters).
pub fn from_val(v: Val) -> Option<Filter> {
    let k = kind_of(v)?;
    let s = &v.as_obj()?.slots;
    let g = |i: usize| s.get(i).copied().unwrap_or(Val::UNDEF);
    Some(match k {
        Kind::Blur => Filter::Blur { bx: num(g(0)), by: num(g(1)), q: quality(g(2)) },
        Kind::Glow => Filter::Shadow {
            color: color_alpha(g(0), g(1)),
            bx: num(g(2)),
            by: num(g(3)),
            strength: num(g(4)),
            q: quality(g(5)),
            inner: truthy(g(6)),
            knockout: truthy(g(7)),
            composite: true,
            dx: 0.0,
            dy: 0.0,
        },
        Kind::DropShadow => {
            let (dist, ang) = (num(g(0)), num(g(1)).to_radians());
            Filter::Shadow {
                color: color_alpha(g(2), g(3)),
                bx: num(g(4)),
                by: num(g(5)),
                strength: num(g(6)),
                q: quality(g(7)),
                inner: truthy(g(8)),
                knockout: truthy(g(9)),
                composite: !truthy(g(10)),
                dx: libm::cos(ang) * dist,
                dy: libm::sin(ang) * dist,
            }
        }
        Kind::Bevel => {
            let (dist, ang) = (num(g(0)), num(g(1)).to_radians());
            let ty = crate::conv::to_rust_string(g(10)).unwrap_or_default();
            Filter::Bevel {
                hi: color_alpha(g(2), g(3)),
                sh: color_alpha(g(4), g(5)),
                bx: num(g(6)),
                by: num(g(7)),
                strength: num(g(8)),
                q: quality(g(9)),
                kind: match ty.as_str() {
                    "outer" => 0,
                    "full" => 2,
                    _ => 1,
                },
                knockout: truthy(g(11)),
                dx: libm::cos(ang) * dist,
                dy: libm::sin(ang) * dist,
            }
        }
        Kind::ColorMatrix => {
            let mut m = [0f32; 20];
            for i in [0, 6, 12, 18] {
                m[i] = 1.0;
            }
            if let Some(ObjKind::Array(items)) = g(0).as_obj().map(|o| &o.kind) {
                for (i, x) in items.iter().take(20).enumerate() {
                    m[i] = num(*x) as f32;
                }
            }
            Filter::Matrix(m)
        }
    })
}

const PASS_SCALES: [f64; 15] = [1.0, 2.1, 2.7, 3.1, 3.5, 3.8, 4.0, 4.2, 4.4, 4.6, 5.0, 6.0, 6.0, 7.0, 7.0];

fn blur_extent(b: f64, q: u32) -> f64 {
    if q == 0 {
        return 0.0;
    }
    (PASS_SCALES[q.clamp(1, 15) as usize - 1] * b.min(255.0)).max(0.0)
}

impl Filter {
    /// Scale the filter for rendering at a different resolution.
    pub fn scaled(&self, sx: f64, sy: f64) -> Filter {
        let sb = |b: f64, s: f64| (b - 1.0).max(0.0) * s + 1.0;
        let mut f = self.clone();
        match &mut f {
            Filter::Blur { bx, by, .. } => {
                *bx = sb(*bx, sx);
                *by = sb(*by, sy);
            }
            Filter::Shadow { bx, by, dx, dy, .. } | Filter::Bevel { bx, by, dx, dy, .. } => {
                *bx = sb(*bx, sx);
                *by = sb(*by, sy);
                *dx *= sx;
                *dy *= sy;
            }
            Filter::Matrix(_) => {}
        }
        f
    }

    /// How far the filter grows a rectangle: (left, top, right, bottom).
    pub fn margins(&self) -> (f64, f64, f64, f64) {
        match *self {
            Filter::Blur { bx, by, q } => {
                let (x, y) = (blur_extent(bx, q), blur_extent(by, q));
                (x, y, x, y)
            }
            Filter::Shadow { bx, by, q, inner, dx, dy, .. } => {
                if inner {
                    return (0.0, 0.0, 0.0, 0.0);
                }
                let (x, y) = (blur_extent(bx, q), blur_extent(by, q));
                (x + (-dx).max(0.0), y + (-dy).max(0.0), x + dx.max(0.0), y + dy.max(0.0))
            }
            Filter::Bevel { bx, by, q, dx, dy, .. } => {
                let (x, y) = (blur_extent(bx, q) + dx.abs(), blur_extent(by, q) + dy.abs());
                (x, y, x, y)
            }
            Filter::Matrix(_) => (0.0, 0.0, 0.0, 0.0),
        }
    }
}

// ------------------------------------------------------------------ blur

/// One box pass along rows or columns of a single channel. Lines are
/// independent, so they are shared out among the render threads. Each
/// output is (window sum + frac * the two pixels just outside) / size,
/// pixels outside the plane counting as 0.
fn box_pass(src: &[u8], dst: &mut [u8], w: usize, h: usize, size: f64, horizontal: bool) {
    let radius = (size - 1.0) / 2.0;
    let ri = radius.floor() as isize;
    let frac = (radius - ri as f64) as f32;
    let inv = 1.0 / size as f32;
    let out = super::pool::SharedMut(dst.as_mut_ptr());
    let value = |sum: u32, outer: u32| ((sum as f32 + frac * outer as f32) * inv).floor().clamp(0.0, 255.0) as u8;
    if horizontal {
        let piece = (65536 / w.max(1)).max(1);
        super::pool::par_for(h, piece, &|range| {
            // each line is padded with zeros so the window needs no bounds checks
            let pad = ri as usize + 1;
            let mut buf = vec![0u8; w + 2 * pad];
            for line in range {
                buf[pad..pad + w].copy_from_slice(&src[line * w..][..w]);
                // lines write only their own pixels
                let o = unsafe { out.slice(line * w, w) };
                let get = |i: isize| buf[(i + pad as isize) as usize] as u32;
                let mut sum: u32 = (-ri..=ri).map(get).sum();
                for (i, d) in o.iter_mut().enumerate() {
                    let i = i as isize;
                    *d = value(sum, get(i - ri - 1) + get(i + ri + 1));
                    sum = sum + get(i + ri + 1) - get(i - ri);
                }
            }
        });
        return;
    }
    // down the columns: walk the rows in order with a running sum per
    // column (reads and writes whole rows, which caches well)
    let zeros = vec![0u8; w];
    let row = |i: isize| if i < 0 || i >= h as isize { &zeros[..] } else { &src[i as usize * w..][..w] };
    let piece = (65536 / h.max(1)).clamp(64, w.max(64));
    super::pool::par_for(w, piece, &|cols| {
        let (c0, n) = (cols.start, cols.len());
        let mut sums = vec![0u32; n];
        for i in -ri..=ri {
            for (s, &v) in sums.iter_mut().zip(&row(i)[c0..c0 + n]) {
                *s += v as u32;
            }
        }
        for i in 0..h as isize {
            let (up, down, old) = (&row(i - ri - 1)[c0..c0 + n], &row(i + ri + 1)[c0..c0 + n], &row(i - ri)[c0..c0 + n]);
            // columns write only their own pixels
            let o = unsafe { out.slice(i as usize * w + c0, n) };
            for k in 0..n {
                o[k] = value(sums[k], up[k] as u32 + down[k] as u32);
                sums[k] = sums[k] + down[k] as u32 - old[k] as u32;
            }
        }
    });
}

/// Blur one channel plane in place.
pub fn blur_plane(p: &mut Vec<u8>, w: usize, h: usize, bx: f64, by: f64, q: u32) {
    let mut tmp = vec![0u8; p.len()];
    for _ in 0..q {
        if bx.min(255.0) > 1.0 {
            box_pass(p, &mut tmp, w, h, bx.min(255.0), true);
            std::mem::swap(p, &mut tmp);
        }
        if by.min(255.0) > 1.0 {
            box_pass(p, &mut tmp, w, h, by.min(255.0), false);
            std::mem::swap(p, &mut tmp);
        }
    }
}

fn planes(px: &[u32]) -> [Vec<u8>; 4] {
    let mut out = [vec![0u8; px.len()], vec![0u8; px.len()], vec![0u8; px.len()], vec![0u8; px.len()]];
    for (i, &c) in px.iter().enumerate() {
        out[0][i] = (c >> 24) as u8;
        out[1][i] = (c >> 16) as u8;
        out[2][i] = (c >> 8) as u8;
        out[3][i] = c as u8;
    }
    out
}

fn alpha_plane(px: &[u32]) -> Vec<u8> {
    px.iter().map(|c| (c >> 24) as u8).collect()
}

/// Sample a plane at an integer offset (outside is 0).
#[inline]
fn at(p: &[u8], w: usize, h: usize, x: isize, y: isize) -> f32 {
    if x < 0 || y < 0 || x >= w as isize || y >= h as isize {
        0.0
    } else {
        p[y as usize * w + x as usize] as f32 / 255.0
    }
}

#[inline]
fn pack(c: [f32; 4]) -> u32 {
    let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
    let a = q(c[3]);
    let ch = |v: f32| q(v).min(a);
    (a << 24) | (ch(c[0]) << 16) | (ch(c[1]) << 8) | ch(c[2])
}

#[inline]
fn unpack(c: u32) -> [f32; 4] {
    [((c >> 16) & 0xFF) as f32 / 255.0, ((c >> 8) & 0xFF) as f32 / 255.0, (c & 0xFF) as f32 / 255.0, (c >> 24) as f32 / 255.0]
}

/// Premultiplied normalized color of a straight ARGB value.
fn pcolor(c: u32) -> [f32; 4] {
    let a = (c >> 24) as f32 / 255.0;
    let s = |v: u32| ((c >> v) & 0xFF) as f32 / 255.0;
    [s(16), s(8), s(0), a]
}

/// Apply a filter to a premultiplied layer, in place. The layer must already
/// include room for the filter's margins.
pub fn apply(f: &Filter, px: &mut [u32], w: usize, h: usize) {
    match *f {
        Filter::Blur { bx, by, q } => {
            if q == 0 || (bx <= 1.0 && by <= 1.0) {
                return;
            }
            let mut p = planes(px);
            for pl in p.iter_mut() {
                blur_plane(pl, w, h, bx, by, q);
            }
            let out = super::pool::SharedMut(px.as_mut_ptr());
            super::pool::par_for(px.len(), 1 << 15, &|range| {
                // chunks are disjoint
                let px = unsafe { out.slice(range.start, range.len()) };
                for (c, i) in px.iter_mut().zip(range) {
                    let a = p[0][i] as u32;
                    let ch = |v: u8| (v as u32).min(a);
                    *c = (a << 24) | (ch(p[1][i]) << 16) | (ch(p[2][i]) << 8) | ch(p[3][i]);
                }
            });
        }
        Filter::Shadow { color, bx, by, strength, q, inner, knockout, composite, dx, dy } => {
            let mut a = alpha_plane(px);
            blur_plane(&mut a, w, h, bx, by, q);
            let (ox, oy) = (dx.round() as isize, dy.round() as isize);
            let col = pcolor(color | 0xFF00_0000);
            let ca = (color >> 24) as f32 / 255.0;
            let st = strength as f32;
            let out_px = super::pool::SharedMut(px.as_mut_ptr());
            super::pool::par_for(h, (16384 / w.max(1)).max(1), &|rows| {
            // rows are disjoint
            let px = unsafe { out_px.slice(rows.start * w, rows.len() * w) };
            for y in rows.clone() {
                for x in 0..w {
                    let i = (y - rows.start) * w + x;
                    let blur = at(&a, w, h, x as isize - ox, y as isize - oy);
                    // an outer shadow drawn under the pixel: none here, or
                    // an opaque pixel hides it (pack(unpack(p)) == p)
                    if !inner && composite && !knockout && (blur == 0.0 || px[i] >> 24 == 255) {
                        continue;
                    }
                    let dest = unpack(px[i]);
                    let mut out = [0f32; 4];
                    if inner {
                        let al = ca * ((1.0 - blur) * st).clamp(0.0, 1.0);
                        for k in 0..4 {
                            out[k] = if knockout || !composite {
                                col[k] * al * dest[3]
                            } else {
                                col[k] * al * dest[3] + dest[k] * (1.0 - al)
                            };
                        }
                    } else {
                        let al = ca * (blur * st).clamp(0.0, 1.0);
                        for k in 0..4 {
                            out[k] = if knockout {
                                col[k] * al * (1.0 - dest[3])
                            } else if composite {
                                col[k] * al * (1.0 - dest[3]) + dest[k]
                            } else {
                                col[k] * al
                            };
                        }
                    }
                    px[i] = pack(out);
                }
            }
            });
        }
        Filter::Bevel { hi, sh, bx, by, strength, q, kind, knockout, dx, dy } => {
            let mut a = alpha_plane(px);
            blur_plane(&mut a, w, h, bx, by, q);
            let (ox, oy) = (dx.round() as isize, dy.round() as isize);
            let (hc, sc) = (pcolor(hi), pcolor(sh));
            let (ha, sa) = ((hi >> 24) as f32 / 255.0, (sh >> 24) as f32 / 255.0);
            let st = strength as f32;
            let outer = kind == 0 || kind == 2;
            let innr = kind == 1 || kind == 2;
            let out_px = super::pool::SharedMut(px.as_mut_ptr());
            super::pool::par_for(h, (16384 / w.max(1)).max(1), &|rows| {
            // rows are disjoint
            let px = unsafe { out_px.slice(rows.start * w, rows.len() * w) };
            for y in rows.clone() {
                for x in 0..w {
                    let i = (y - rows.start) * w + x;
                    // an inner bevel only shows over the pixel itself
                    if innr && !outer && !knockout && px[i] == 0 {
                        continue;
                    }
                    let (xi, yi) = (x as isize, y as isize);
                    let left = at(&a, w, h, xi - ox, yi - oy);
                    let right = at(&a, w, h, xi + ox, yi + oy);
                    let hl = ((left - right) * st).clamp(0.0, 1.0);
                    let sd = ((right - left) * st).clamp(0.0, 1.0);
                    // no light and no shade: the pixel stays as it is
                    if hl == 0.0 && sd == 0.0 && !knockout {
                        continue;
                    }
                    let dest = unpack(px[i]);
                    let mut glow = [0f32; 4];
                    for k in 0..3 {
                        glow[k] = hc[k] * ha * hl + sc[k] * sa * sd;
                    }
                    glow[3] = ha * hl + sa * sd;
                    let mut out = [0f32; 4];
                    for k in 0..4 {
                        out[k] = if innr && outer {
                            if knockout {
                                glow[k]
                            } else {
                                dest[k] - dest[k] * glow[3] + glow[k]
                            }
                        } else if innr {
                            if knockout {
                                glow[k] * dest[3]
                            } else {
                                glow[k] * dest[3] + dest[k] * (1.0 - glow[3])
                            }
                        } else if knockout {
                            glow[k] - glow[k] * dest[3]
                        } else {
                            dest[k] + glow[k] - glow[k] * dest[3]
                        };
                    }
                    px[i] = pack(out);
                }
            }
            });
        }
        Filter::Matrix(m) => {
            let n = px.len();
            let out = super::pool::SharedMut(px.as_mut_ptr());
            // only alpha scaled (or nothing at all): color channels pass
            // through exactly, so a table gives the same result
            let ident_rgb = (0..3).all(|r| (0..5).all(|c| m[r * 5 + c] == if r == c { 1.0 } else { 0.0 }));
            if ident_rgb && m[15] == 0.0 && m[16] == 0.0 && m[17] == 0.0 {
                let table: [u32; 256] = std::array::from_fn(|a| (((m[18] * a as f32 + m[19]).clamp(0.0, 255.0) + 0.5) as u32).min(255));
                super::pool::par_for(n, 1 << 16, &|range| {
                    // chunks are disjoint
                    let px = unsafe { out.slice(range.start, range.len()) };
                    for c in px.iter_mut() {
                        let u = unmul(*c);
                        *c = premul((table[(u >> 24) as usize] << 24) | (u & 0xFF_FFFF));
                    }
                });
                return;
            }
            super::pool::par_for(n, 1 << 16, &|range| {
                // chunks are disjoint
                let px = unsafe { out.slice(range.start, range.len()) };
                // neighbouring pixels are often equal
                let (mut last_in, mut last_out) = (!px.first().copied().unwrap_or(0), 0);
                for c in px.iter_mut() {
                    if *c == last_in {
                        *c = last_out;
                        continue;
                    }
                    last_in = *c;
                    let u = unmul(*c);
                    let v = [((u >> 16) & 0xFF) as f32, ((u >> 8) & 0xFF) as f32, (u & 0xFF) as f32, (u >> 24) as f32];
                    let row = |r: usize| {
                        let o = m[r * 5] * v[0] + m[r * 5 + 1] * v[1] + m[r * 5 + 2] * v[2] + m[r * 5 + 3] * v[3] + m[r * 5 + 4];
                        (o.clamp(0.0, 255.0) + 0.5) as u32 & 0x1FF
                    };
                    let (r, g, b, a) = (row(0).min(255), row(1).min(255), row(2).min(255), row(3).min(255));
                    *c = premul((a << 24) | (r << 16) | (g << 8) | b);
                    last_out = *c;
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn box_blur_spreads_and_keeps_mass() {
        let (w, h) = (16, 1);
        let mut p = vec![0u8; w];
        p[8] = 255;
        blur_plane(&mut p, w, h, 3.0, 0.0, 1);
        assert_eq!(&p[6..11], &[0, 85, 85, 85, 0]);
    }

    #[test]
    fn alpha_only_color_matrix_matches_general_path() {
        let px: Vec<u32> = (0..70_000u32).map(|i| premul(i.wrapping_mul(2_654_435_761))).collect();
        for k in [1.0f32, 0.3, 0.88, 0.0, 1.7] {
            let mut m = [0f32; 20];
            for i in [0, 6, 12] {
                m[i] = 1.0;
            }
            m[18] = k;
            let mut fast = px.clone();
            apply(&Filter::Matrix(m), &mut fast, px.len(), 1);
            // a tiny red term forces the general path, then is compared away
            let mut slow = px.clone();
            m[4] = 1e-9;
            apply(&Filter::Matrix(m), &mut slow, px.len(), 1);
            assert_eq!(fast, slow, "alpha {k}");
        }
    }

    /// The original line-by-line box pass, kept as the reference.
    fn box_pass_ref(src: &[u8], dst: &mut [u8], w: usize, h: usize, size: f64, horizontal: bool) {
        let radius = (size - 1.0) / 2.0;
        let ri = radius.floor() as isize;
        let frac = (radius - ri as f64) as f32;
        let inv = 1.0 / size as f32;
        let (n, lines) = if horizontal { (w, h) } else { (h, w) };
        let pad = ri as usize + 1;
        let mut buf = vec![0u8; n + 2 * pad];
        for line in 0..lines {
            for i in 0..n {
                buf[pad + i] = src[if horizontal { line * w + i } else { i * w + line }];
            }
            let get = |i: isize| buf[(i + pad as isize) as usize] as u32;
            let mut sum: u32 = (-ri..=ri).map(|i| get(i.clamp(-(pad as isize), n as isize))).sum();
            for i in 0..n as isize {
                let outer = (get(i - ri - 1) + get(i + ri + 1)) as f32;
                let v = (sum as f32 + frac * outer) * inv;
                let at = if horizontal { line * w + i as usize } else { i as usize * w + line };
                dst[at] = (v.floor() as i32).clamp(0, 255) as u8;
                sum = sum + get(i + ri + 1) - get(i - ri);
            }
        }
    }

    #[test]
    fn box_pass_matches_reference() {
        let mut seed = 12345u32;
        for &(w, h) in &[(1usize, 1usize), (7, 3), (96, 96), (130, 70), (300, 5), (5, 300)] {
            let src: Vec<u8> = (0..w * h)
                .map(|_| {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                    if seed >> 30 == 0 { 0 } else { (seed >> 16) as u8 }
                })
                .collect();
            for size in [1.5, 2.0, 3.0, 4.7, 9.0, 20.3, 255.0] {
                for horizontal in [true, false] {
                    let (mut a, mut b) = (vec![0u8; w * h], vec![0u8; w * h]);
                    box_pass(&src, &mut a, w, h, size, horizontal);
                    box_pass_ref(&src, &mut b, w, h, size, horizontal);
                    assert_eq!(a, b, "{w}x{h} size {size} horizontal {horizontal}");
                }
            }
        }
    }

    #[test]
    fn pack_unpack_round_trips_premultiplied_pixels() {
        // the shadow and bevel skips leave pixels untouched where the full
        // computation would give pack(unpack(p))
        for a in 0..=255u32 {
            for c in 0..=a {
                let p = (a << 24) | (c << 16) | ((a - c) << 8) | (c / 2);
                assert_eq!(pack(unpack(p)), p);
            }
        }
    }

    #[test]
    fn color_matrix_identity_keeps_pixels() {
        let mut m = [0f32; 20];
        for i in [0, 6, 12, 18] {
            m[i] = 1.0;
        }
        let mut px = [0xFF12_3456u32, 0x8040_2010];
        apply(&Filter::Matrix(m), &mut px, 2, 1);
        assert_eq!(px, [0xFF12_3456, 0x8040_2010]);
    }
}
