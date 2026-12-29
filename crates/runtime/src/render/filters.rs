//! Bitmap filters on premultiplied layers: Blur, Glow, DropShadow, Bevel and
//! ColorMatrix. Blur is Flash's fractional box blur, repeated per quality
//! pass, with its rounding (from Ruffle's implementation).

use crate::flash::bitmapdata::{premul, unmul, UNMUL};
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
    /// A hash of the filter: equal ones do the same.
    pub fn print(&self) -> u64 {
        let all = |k: u64, v: &[u64]| v.iter().fold(k, |h, &v| super::work::mix(h, v));
        let b = f64::to_bits;
        match *self {
            Filter::Blur { bx, by, q } => all(1, &[b(bx), b(by), q as u64]),
            Filter::Shadow { color, bx, by, strength, q, inner, knockout, composite, dx, dy } => {
                let flags = (inner as u64) | (knockout as u64) << 1 | (composite as u64) << 2;
                all(2, &[color as u64, b(bx), b(by), b(strength), q as u64, flags, b(dx), b(dy)])
            }
            Filter::Bevel { hi, sh, bx, by, strength, q, kind, knockout, dx, dy } => {
                all(3, &[(hi as u64) << 32 | sh as u64, b(bx), b(by), b(strength), q as u64, (kind as u64) << 1 | knockout as u64, b(dx), b(dy)])
            }
            Filter::Matrix(m) => all(4, &m.map(|v| v.to_bits() as u64)),
        }
    }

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

use crate::simd::wide;

/// unmul's factor for each alpha, 65536 (which changes nothing) for 255.
static UNMUL_ANY: [u32; 256] = {
    let mut t = UNMUL;
    t[255] = 65536;
    t
};

/// The channel of `p` at bit `sh`, unmultiplied (`k`: its factor) and
/// premultiplied again by the alpha `a`.
#[inline(always)]
fn channel_to(p: u32, sh: u32, k: u32, a: u32) -> u32 {
    let v = ((((p >> sh) & 0xFF) * k + 0x8000) >> 16).min(255);
    let x = v * a + 127;
    (x + 1 + (x >> 8)) >> 8
}

/// (window sum + frac * the two pixels just outside) / size, rounded down.
/// Everything is positive, so dropping the fraction rounds down.
#[inline(always)]
fn box_value(sum: u32, outer: u32, frac: f32, inv: f32) -> u8 {
    let v = ((sum as i32 as f32 + frac * outer as i32 as f32) * inv).min(255.0);
    v as i32 as u8
}

wide! {
    /// One row of a box pass down the columns: `sums` holds the window
    /// sums, `up` and `down` the rows just outside it, `old` its first row.
    fn box_row(out: &mut [u8], sums: &mut [u32], up: &[u8], down: &[u8], old: &[u8], frac: f32, inv: f32) {
        let n = out.len();
        let (sums, up, down, old) = (&mut sums[..n], &up[..n], &down[..n], &old[..n]);
        for k in 0..n {
            out[k] = box_value(sums[k], up[k] as u32 + down[k] as u32, frac, inv);
            sums[k] = sums[k] + down[k] as u32 - old[k] as u32;
        }
    }

    fn add_row(sums: &mut [u32], row: &[u8]) {
        for (s, &v) in sums.iter_mut().zip(row) {
            *s += v as u32;
        }
    }

    /// Rows and columns swapped, in 16 x 16 blocks.
    fn transpose(src: &[u8], dst: &mut [u8], w: usize, h: usize) {
        assert!(src.len() >= w * h && dst.len() >= w * h);
        const B: usize = 16;
        for y0 in (0..h).step_by(B) {
            for x0 in (0..w).step_by(B) {
                if y0 + B <= h && x0 + B <= w {
                    let mut t = [[0u8; B]; B];
                    for (j, r) in t.iter_mut().enumerate() {
                        r.copy_from_slice(&src[(y0 + j) * w + x0..][..B]);
                    }
                    // four rounds of interleaving the first half's rows
                    // with the second's transpose the block
                    for _ in 0..4 {
                        let mut n = [[0u8; B]; B];
                        for j in 0..B / 2 {
                            let (a, b) = (t[j], t[j + B / 2]);
                            for k in 0..B / 2 {
                                n[2 * j][2 * k] = a[k];
                                n[2 * j][2 * k + 1] = b[k];
                                n[2 * j + 1][2 * k] = a[B / 2 + k];
                                n[2 * j + 1][2 * k + 1] = b[B / 2 + k];
                            }
                        }
                        t = n;
                    }
                    for (j, r) in t.iter().enumerate() {
                        dst[(x0 + j) * h + y0..][..B].copy_from_slice(r);
                    }
                } else {
                    for y in y0..(y0 + B).min(h) {
                        for x in x0..(x0 + B).min(w) {
                            dst[x * h + y] = src[y * w + x];
                        }
                    }
                }
            }
        }
    }

    fn alpha_row(px: &[u32], out: &mut [u8]) {
        for (o, c) in out.iter_mut().zip(px) {
            *o = (c >> 24) as u8;
        }
    }
}

/// Pixels one thread takes at a time: the loops above do this many in some
/// tens of microseconds, about what waking another thread costs.
const PIECE: usize = 1 << 17;

/// One box pass down the columns of a single channel: walks the rows in
/// order with a running sum per column. Each output is (window sum + frac *
/// the two pixels just outside) / size, pixels outside the plane counting
/// as 0.
fn box_down(src: &[u8], dst: &mut [u8], w: usize, h: usize, size: f64) {
    let radius = (size - 1.0) / 2.0;
    let ri = radius.floor() as isize;
    let frac = (radius - ri as f64) as f32;
    let inv = 1.0 / size as f32;
    let out = super::pool::SharedMut(dst.as_mut_ptr());
    let zeros = vec![0u8; w];
    let row = |i: isize| if i < 0 || i >= h as isize { &zeros[..] } else { &src[i as usize * w..][..w] };
    let piece = (PIECE / h.max(1)).clamp(64, w.max(64));
    super::pool::par_for(w, piece, &|cols| {
        let (c0, n) = (cols.start, cols.len());
        let mut sums = vec![0u32; n];
        for i in 0..=ri.min(h as isize - 1) {
            add_row(&mut sums, &row(i)[c0..c0 + n]);
        }
        for i in 0..h as isize {
            let (up, down, old) = (&row(i - ri - 1)[c0..c0 + n], &row(i + ri + 1)[c0..c0 + n], &row(i - ri)[c0..c0 + n]);
            // columns write only their own pixels
            let o = unsafe { out.slice(i as usize * w + c0, n) };
            box_row(o, &mut sums, up, down, old, frac, inv);
        }
    });
}

/// Blur one channel plane in place. (Passes along the rows run down the
/// columns of the plane turned over: the order of the passes matters, as
/// each rounds.)
pub fn blur_plane(p: &mut Vec<u8>, w: usize, h: usize, bx: f64, by: f64, q: u32) {
    let (bx, by) = (bx.min(255.0), by.min(255.0));
    if w == 0 || h == 0 || q == 0 || !(bx > 1.0 || by > 1.0) {
        return;
    }
    let mut tmp = vec![0u8; p.len()];
    if bx > 1.0 && !(by > 1.0) {
        transpose(p, &mut tmp, w, h);
        for _ in 0..q {
            box_down(&tmp, p, h, w, bx);
            std::mem::swap(p, &mut tmp);
        }
        transpose(&tmp, p, h, w);
        return;
    }
    for _ in 0..q {
        if bx > 1.0 {
            transpose(p, &mut tmp, w, h);
            box_down(&tmp, p, h, w, bx);
            transpose(p, &mut tmp, h, w);
            std::mem::swap(p, &mut tmp);
        }
        box_down(p, &mut tmp, w, h, by);
        std::mem::swap(p, &mut tmp);
    }
}

/// A blurred alpha plane, held only where it can be other than 0.
struct Glow {
    p: Vec<u8>,
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
}

impl Glow {
    /// The alpha of `px` (w x h), blurred.
    fn new(px: &[u32], w: usize, h: usize, bx: f64, by: f64, q: u32) -> Glow {
        // rows and columns that hold alpha
        let (mut x0, mut x1, mut y0, mut y1) = (w, 0, h, 0);
        for (y, r) in px.chunks_exact(w.max(1)).enumerate().take(h) {
            let Some(a) = r.iter().position(|c| c >> 24 != 0) else { continue };
            let b = r.iter().rposition(|c| c >> 24 != 0).unwrap_or(a) + 1;
            (x0, x1, y0, y1) = (x0.min(a), x1.max(b), y0.min(y), y + 1);
        }
        if x0 >= x1 {
            return Glow { p: Vec::new(), x0: 0, y0: 0, w: 0, h: 0 };
        }
        // each pass reaches this far
        let reach = |b: f64| if b.min(255.0) > 1.0 { (((b.min(255.0) - 1.0) / 2.0).floor() as usize + 1) * q as usize } else { 0 };
        let (rx, ry) = (reach(bx), reach(by));
        let (x0, y0) = (x0.saturating_sub(rx), y0.saturating_sub(ry));
        let (gw, gh) = ((x1 + rx).min(w) - x0, (y1 + ry).min(h) - y0);
        let mut p = vec![0u8; gw * gh];
        for (y, o) in p.chunks_exact_mut(gw).enumerate() {
            alpha_row(&px[(y0 + y) * w + x0..][..gw], o);
        }
        blur_plane(&mut p, gw, gh, bx, by, q);
        Glow { p, x0, y0, w: gw, h: gh }
    }

    /// Row y - oy moved right by ox, into `out` (outside is 0). False if it
    /// holds nothing.
    fn row(&self, y: isize, ox: isize, oy: isize, out: &mut [u8]) -> bool {
        let gy = y - oy - self.y0 as isize;
        if gy < 0 || gy >= self.h as isize {
            out.fill(0);
            return false;
        }
        let src = &self.p[gy as usize * self.w..][..self.w];
        // out[x] = src[x - at]
        let at = self.x0 as isize + ox;
        let a = at.clamp(0, out.len() as isize);
        let b = (at + self.w as isize).clamp(a, out.len() as isize);
        out[..a as usize].fill(0);
        out[b as usize..].fill(0);
        out[a as usize..b as usize].copy_from_slice(&src[(a - at) as usize..(b - at) as usize]);
        a < b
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

#[inline(always)]
fn pack(c: [f32; 4]) -> u32 {
    let q = |v: f32| (v.max(0.0).min(1.0) * 255.0 + 0.5) as i32 as u32;
    let a = q(c[3]);
    let ch = |v: f32| q(v).min(a);
    (a << 24) | (ch(c[0]) << 16) | (ch(c[1]) << 8) | ch(c[2])
}

#[inline(always)]
fn unpack(c: u32) -> [f32; 4] {
    let f = |v: u32| v as i32 as f32 / 255.0;
    [f((c >> 16) & 0xFF), f((c >> 8) & 0xFF), f(c & 0xFF), f(c >> 24)]
}

/// Premultiplied normalized color of a straight ARGB value.
fn pcolor(c: u32) -> [f32; 4] {
    let a = (c >> 24) as f32 / 255.0;
    let s = |v: u32| ((c >> v) & 0xFF) as f32 / 255.0;
    [s(16), s(8), s(0), a]
}

thread_local! {
    /// rows of blurred alpha
    static BLUR: std::cell::RefCell<(Vec<u8>, Vec<u8>)> = const { std::cell::RefCell::new((Vec::new(), Vec::new())) };
}

/// Run `f` on each row of a layer, large ones on the render pool.
fn rows(px: &mut [u32], w: usize, h: usize, f: &(dyn Fn(usize, &mut [u32]) + Sync)) {
    super::pool::par_rows(&mut px[..w * h], w, PIECE / 4 / w.max(1), f);
}

#[inline(always)]
fn unit(v: f32) -> f32 {
    v.max(0.0).min(1.0)
}

#[inline(always)]
fn shadow_px(p: u32, blur: u8, col: [f32; 4], ca: f32, st: f32, inner: bool, knockout: bool, composite: bool) -> u32 {
    let dest = unpack(p);
    let b = blur as i32 as f32 / 255.0;
    let mut out = [0f32; 4];
    if inner {
        let al = ca * unit((1.0 - b) * st);
        for k in 0..4 {
            out[k] = if knockout || !composite { col[k] * al * dest[3] } else { col[k] * al * dest[3] + dest[k] * (1.0 - al) };
        }
    } else {
        let al = ca * unit(b * st);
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
    pack(out)
}

/// The colors of a bevel: light and shade, their alphas and the strength.
struct BevelColors {
    hc: [f32; 4],
    sc: [f32; 4],
    ha: f32,
    sa: f32,
    st: f32,
}

#[inline(always)]
fn bevel_px(p: u32, left: u8, right: u8, c: &BevelColors, innr: bool, outer: bool, knockout: bool) -> u32 {
    let f = |v: u8| v as i32 as f32 / 255.0;
    let (left, right) = (f(left), f(right));
    let hl = unit((left - right) * c.st);
    let sd = unit((right - left) * c.st);
    let dest = unpack(p);
    let mut glow = [0f32; 4];
    for k in 0..3 {
        glow[k] = c.hc[k] * c.ha * hl + c.sc[k] * c.sa * sd;
    }
    glow[3] = c.ha * hl + c.sa * sd;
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
    // no light and no shade: the pixel stays as it is; an inner bevel only
    // shows over the pixel itself
    let keep = !knockout && ((hl == 0.0 && sd == 0.0) || (innr && !outer && p == 0));
    let v = pack(out);
    if keep { p } else { v }
}

wide! {
    fn shadow_under(px: &mut [u32], blur: &[u8], col: [f32; 4], ca: f32, st: f32) {
        for (p, &b) in px.iter_mut().zip(blur) {
            let v = shadow_px(*p, b, col, ca, st, false, false, true);
            // no shadow here, or an opaque pixel hides it
            *p = if (b == 0) | (*p >> 24 == 255) { *p } else { v };
        }
    }

    fn shadow_inner(px: &mut [u32], blur: &[u8], col: [f32; 4], ca: f32, st: f32) {
        for (p, &b) in px.iter_mut().zip(blur) {
            *p = shadow_px(*p, b, col, ca, st, true, false, true);
        }
    }

    fn shadow_other(px: &mut [u32], blur: &[u8], col: [f32; 4], ca: f32, st: f32, inner: bool, knockout: bool, composite: bool) {
        for (p, &b) in px.iter_mut().zip(blur) {
            *p = shadow_px(*p, b, col, ca, st, inner, knockout, composite);
        }
    }

    fn bevel_inner(px: &mut [u32], left: &[u8], right: &[u8], c: &BevelColors) {
        for ((p, &l), &r) in px.iter_mut().zip(left).zip(right) {
            *p = bevel_px(*p, l, r, c, true, false, false);
        }
    }

    fn bevel_other(px: &mut [u32], left: &[u8], right: &[u8], c: &BevelColors, innr: bool, outer: bool, knockout: bool) {
        for ((p, &l), &r) in px.iter_mut().zip(left).zip(right) {
            *p = bevel_px(*p, l, r, c, innr, outer, knockout);
        }
    }

    /// A color matrix on opaque pixels.
    fn matrix_opaque(px: &mut [u32], m: &[f32; 20]) {
        for p in px {
            let f = |s: u32| ((*p >> s) & 0xFF) as i32 as f32;
            let v = [f(16), f(8), f(0), 255.0f32];
            let row = |r: usize| {
                let o = m[r * 5] * v[0] + m[r * 5 + 1] * v[1] + m[r * 5 + 2] * v[2] + m[r * 5 + 3] * v[3] + m[r * 5 + 4];
                (o.max(0.0).min(255.0) + 0.5) as i32 as u32
            };
            let (r, g, b, a) = (row(0), row(1), row(2), row(3));
            // (v * 255 + 127) / 255 = v: opaque results need no exception
            let k = |v: u32| {
                let x = v * a + 127;
                (x + 1 + (x >> 8)) >> 8
            };
            *p = (a << 24) | (k(r) << 16) | (k(g) << 8) | k(b);
        }
    }

    /// A color matrix on any pixels: unmul (`k`: its factor for each, 65536
    /// for an opaque one, which changes nothing), the matrix, premul.
    fn matrix_any(px: &mut [u32], k: &[u32], m: &[f32; 20]) {
        for (p, &k) in px.iter_mut().zip(k) {
            let f = |s: u32| ((((*p >> s) & 0xFF) * k + 0x8000) >> 16).min(255) as i32 as f32;
            let v = [f(16), f(8), f(0), (*p >> 24) as i32 as f32];
            let row = |r: usize| {
                let o = m[r * 5] * v[0] + m[r * 5 + 1] * v[1] + m[r * 5 + 2] * v[2] + m[r * 5 + 3] * v[3] + m[r * 5 + 4];
                (o.max(0.0).min(255.0) + 0.5) as i32 as u32
            };
            let (r, g, b, a) = (row(0), row(1), row(2), row(3));
            let k = |v: u32| {
                let x = v * a + 127;
                (x + 1 + (x >> 8)) >> 8
            };
            *p = (a << 24) | (k(r) << 16) | (k(g) << 8) | k(b);
        }
    }

    /// New alphas `to` for a row, the colors kept: unmul (`k` as in
    /// matrix_any), then premul.
    fn alpha_any(px: &mut [u32], k: &[u32; 256], to: &[u32; 256]) {
        for ((p, &k), &a) in px.iter_mut().zip(k).zip(to) {
            let (r, g, b) = (channel_to(*p, 16, k, a), channel_to(*p, 8, k, a), channel_to(*p, 0, k, a));
            *p = (a << 24) | (r << 16) | (g << 8) | b;
        }
    }

    fn all_clear(px: &[u32]) -> bool {
        px.iter().fold(0, |a, &p| a | p) == 0
    }

    fn all_opaque(px: &[u32]) -> bool {
        px.iter().fold(u32::MAX, |a, &p| a & p) >> 24 == 255
    }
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
            super::pool::par_chunks(px, 1 << 15, &|at, px| {
                for (c, i) in px.iter_mut().zip(at..) {
                    let a = p[0][i] as u32;
                    let ch = |v: u8| (v as u32).min(a);
                    *c = (a << 24) | (ch(p[1][i]) << 16) | (ch(p[2][i]) << 8) | ch(p[3][i]);
                }
            });
        }
        Filter::Shadow { color, bx, by, strength, q, inner, knockout, composite, dx, dy } => {
            let g = Glow::new(px, w, h, bx, by, q);
            let (ox, oy) = (dx.round() as isize, dy.round() as isize);
            let col = pcolor(color | 0xFF00_0000);
            let ca = (color >> 24) as f32 / 255.0;
            let st = strength as f32;
            // an outer shadow drawn under the pixels: nothing where there
            // is no shadow
            let under = !inner && composite && !knockout;
            rows(px, w, h, &|y, px| {
                BLUR.with_borrow_mut(|(a, _)| {
                    a.resize(w, 0);
                    let any = g.row(y as isize, ox, oy, a);
                    if under {
                        if any {
                            shadow_under(px, a, col, ca, st);
                        }
                    } else if inner && composite && !knockout {
                        shadow_inner(px, a, col, ca, st);
                    } else {
                        shadow_other(px, a, col, ca, st, inner, knockout, composite);
                    }
                });
            });
        }
        Filter::Bevel { hi, sh, bx, by, strength, q, kind, knockout, dx, dy } => {
            let g = Glow::new(px, w, h, bx, by, q);
            let (ox, oy) = (dx.round() as isize, dy.round() as isize);
            let (hc, sc) = (pcolor(hi), pcolor(sh));
            let (ha, sa) = ((hi >> 24) as f32 / 255.0, (sh >> 24) as f32 / 255.0);
            let st = strength as f32;
            let c = BevelColors { hc, sc, ha, sa, st };
            let outer = kind == 0 || kind == 2;
            let innr = kind == 1 || kind == 2;
            rows(px, w, h, &|y, px| {
                BLUR.with_borrow_mut(|(l, r)| {
                    l.resize(w, 0);
                    r.resize(w, 0);
                    // as in Flash: light from the angle's side, so the highlight
                    // samples the blur at p + offset and the shade at p - offset
                    let any = g.row(y as isize, -ox, -oy, l) | g.row(y as isize, ox, oy, r);
                    if !any && !knockout {
                        return;
                    }
                    if innr && !outer && !knockout {
                        bevel_inner(px, l, r, &c);
                    } else {
                        bevel_other(px, l, r, &c, innr, outer, knockout);
                    }
                });
            });
        }
        Filter::Matrix(m) => {
            // only alpha scaled (or nothing at all): color channels pass
            // through exactly, so a table gives the same result
            let ident_rgb = (0..3).all(|r| (0..5).all(|c| m[r * 5 + c] == if r == c { 1.0 } else { 0.0 }));
            if ident_rgb && m[15] == 0.0 && m[16] == 0.0 && m[17] == 0.0 {
                let table: [u32; 256] = std::array::from_fn(|a| (((m[18] * a as f32 + m[19]).clamp(0.0, 255.0) + 0.5) as u32).min(255));
                super::pool::par_chunks(px, 1 << 16, &|_, px| {
                    for part in px.chunks_mut(256) {
                        // what the table keeps stays as it is
                        if table[255] == 255 && all_opaque(part) || table[0] == 0 && all_clear(part) {
                            continue;
                        }
                        let (mut k, mut to) = ([0u32; 256], [0u32; 256]);
                        for ((k, to), p) in k.iter_mut().zip(&mut to).zip(part.iter()) {
                            let a = (p >> 24) as usize;
                            (*k, *to) = (UNMUL_ANY[a], table[a]);
                        }
                        alpha_any(part, &k, &to);
                    }
                });
                return;
            }
            super::pool::par_chunks(px, 1 << 16, &|_, px| {
                // what an empty pixel becomes
                let mut empty = [0u32];
                matrix_any(&mut empty, &[UNMUL_ANY[0]], &m);
                let mut k = [0u32; 256];
                for part in px.chunks_mut(256) {
                    if all_opaque(part) {
                        matrix_opaque(part, &m);
                    } else if all_clear(part) {
                        part.fill(empty[0]);
                    } else {
                        for (k, p) in k.iter_mut().zip(part.iter()) {
                            *k = UNMUL_ANY[(p >> 24) as usize];
                        }
                        matrix_any(part, &k[..part.len()], &m);
                    }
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

    #[test]
    fn color_matrices_match_pixel_by_pixel() {
        let mut r = 77u32;
        let mut next = || {
            r = r.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (r >> 8) ^ (r << 16)
        };
        // empty, opaque and mixed stretches, some invalid (color over alpha)
        let px: Vec<u32> = (0..40_000u32).map(|i| match i / 300 % 5 { 0 => 0, 1 => next() | 0xFF00_0000, 2 => next(), _ => premul(next()) }).collect();
        for round in 0..12 {
            let mut m = [0f32; 20];
            if round < 4 {
                (m[0], m[6], m[12]) = (1.0, 1.0, 1.0);
                (m[18], m[19]) = [(0.5, 0.0), (1.0, 20.0), (-1.0, 255.0), (1.7, -9.0)][round];
            } else {
                m = std::array::from_fn(|i| if i % 5 == 4 { (next() % 120) as f32 - 60.0 } else { (next() % 400) as f32 / 200.0 - 0.7 });
            }
            let want: Vec<u32> = px
                .iter()
                .map(|&c| {
                    let u = unmul(c);
                    let v = [((u >> 16) & 0xFF) as f32, ((u >> 8) & 0xFF) as f32, (u & 0xFF) as f32, (u >> 24) as f32];
                    let row = |r: usize| {
                        let o = m[r * 5] * v[0] + m[r * 5 + 1] * v[1] + m[r * 5 + 2] * v[2] + m[r * 5 + 3] * v[3] + m[r * 5 + 4];
                        ((o.clamp(0.0, 255.0) + 0.5) as u32).min(255)
                    };
                    premul((row(3) << 24) | (row(0) << 16) | (row(1) << 8) | row(2))
                })
                .collect();
            let mut got = px.clone();
            apply(&Filter::Matrix(m), &mut got, px.len(), 1);
            assert!(got == want, "round {round}");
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
                    if horizontal {
                        let (mut t, mut u) = (vec![0u8; w * h], vec![0u8; w * h]);
                        transpose(&src, &mut t, w, h);
                        box_down(&t, &mut u, h, w, size);
                        transpose(&u, &mut a, h, w);
                    } else {
                        box_down(&src, &mut a, w, h, size);
                    }
                    box_pass_ref(&src, &mut b, w, h, size, horizontal);
                    assert_eq!(a, b, "{w}x{h} size {size} horizontal {horizontal}");
                }
            }
        }
    }

    /// Filters on whole layers against the plain per-pixel definition.
    #[test]
    fn shadows_and_bevels_match_reference() {
        let mut seed = 99u32;
        let mut next = move || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (seed >> 8) ^ (seed << 16)
        };
        let blurred = |px: &[u32], w: usize, h: usize, b: f64, q: u32| {
            let mut p: Vec<u8> = px.iter().map(|c| (c >> 24) as u8).collect();
            let mut t = p.clone();
            for _ in 0..q {
                for horizontal in [true, false] {
                    if b > 1.0 {
                        box_pass_ref(&p, &mut t, w, h, b, horizontal);
                        std::mem::swap(&mut p, &mut t);
                    }
                }
            }
            p
        };
        let at = |p: &[u8], w: usize, h: usize, x: isize, y: isize| if x < 0 || y < 0 || x >= w as isize || y >= h as isize { 0 } else { p[y as usize * w + x as usize] };
        for &(w, h) in &[(40usize, 33usize), (97, 21), (64, 64)] {
            let mut px = vec![0u32; w * h];
            for y in h / 4..h / 2 {
                for x in w / 3..w - 5 {
                    px[y * w + x] = premul(if x % 3 == 0 { next() } else { next() | 0xFF00_0000 });
                }
            }
            for (b, q) in [(1.0, 1), (3.5, 1), (6.0, 2), (19.0, 3)] {
                let p = blurred(&px, w, h, b, q);
                for flags in 0..8 {
                    let (inner, knockout, composite) = (flags & 1 != 0, flags & 2 != 0, flags & 4 != 0);
                    let f = Filter::Shadow { color: 0x9A20_4080, bx: b, by: b, strength: 1.7, q, inner, knockout, composite, dx: 3.2, dy: -4.0 };
                    let mut a = px.clone();
                    apply(&f, &mut a, w, h);
                    for y in 0..h {
                        for x in 0..w {
                            let bl = at(&p, w, h, x as isize - 3, y as isize + 4);
                            let c = px[y * w + x];
                            let want = if !inner && composite && !knockout && (bl == 0 || c >> 24 == 255) { c } else { shadow_px(c, bl, pcolor(0xFF20_4080), 0x9A as f32 / 255.0, 1.7, inner, knockout, composite) };
                            assert_eq!(a[y * w + x], want, "shadow {flags} {b} at {x},{y}");
                        }
                    }
                }
                for (kind, knockout) in [(0u8, false), (1, false), (2, false), (1, true)] {
                    let (hi, sh) = (0xC0FF_EEDDu32, 0x8001_0203u32);
                    let f = Filter::Bevel { hi, sh, bx: b, by: b, strength: 1.2, q, kind, knockout, dx: 2.0, dy: 1.0 };
                    let mut a = px.clone();
                    apply(&f, &mut a, w, h);
                    let c = BevelColors { hc: pcolor(hi), sc: pcolor(sh), ha: 192.0 / 255.0, sa: 128.0 / 255.0, st: 1.2 };
                    for y in 0..h {
                        for x in 0..w {
                            let (l, r) = (at(&p, w, h, x as isize + 2, y as isize + 1), at(&p, w, h, x as isize - 2, y as isize - 1));
                            let want = bevel_px(px[y * w + x], l, r, &c, kind >= 1, kind != 1, knockout);
                            assert_eq!(a[y * w + x], want, "bevel {kind} {b} at {x},{y}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn opaque_color_matrix_matches_general_path() {
        let m: [f32; 20] = [0.8, 0.2, -0.1, 0.0, 30.0, 0.1, 0.9, 0.04, 0.01, -20.0, 0.3, 0.3, 0.7, 0.0, 5.0, 0.0, 0.1, 0.0, 0.9, 3.0];
        let px: Vec<u32> = (0..70_000u32).map(|i| i.wrapping_mul(2_654_435_761) | 0xFF00_0000).collect();
        let mut fast = px.clone();
        apply(&Filter::Matrix(m), &mut fast, px.len(), 1);
        for (i, part) in px.chunks(255).enumerate() {
            // a pixel that is not opaque in each part forces the other path
            let mut slow = part.to_vec();
            slow.push(0x8010_2030);
            apply(&Filter::Matrix(m), &mut slow, part.len() + 1, 1);
            assert_eq!(slow[..part.len()], fast[i * 255..][..part.len()]);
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
