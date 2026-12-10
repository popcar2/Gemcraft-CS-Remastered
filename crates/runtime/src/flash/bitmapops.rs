//! BitmapData operations that work on whole regions: noise, perlinNoise,
//! threshold, merge, paletteMap and hitTest.
//!
//! noise uses Flash's Park-Miller generator and perlinNoise Flash's
//! turbulence function, both as Ruffle reconstructed them, so seeded results
//! match Flash Player.

use super::bitmapdata::{bmp, color_arg, point_arg, premul, rect_arg, unmul, BmpData};
use super::geom;
use super::*;

// ------------------------------------------------------------------ noise

struct Lehmer(u32);

impl Lehmer {
    fn next(&mut self) -> u32 {
        self.0 = ((self.0 as u64 * 16_807) % 2_147_483_647) as u32;
        self.0
    }
    fn range(&mut self, lo: u8, hi: u8) -> u8 {
        if hi < lo {
            return lo;
        }
        lo.wrapping_add((self.next() % ((hi - lo) as u32 + 1)) as u8)
    }
}

fn noise(t: Val, a: &[Val]) -> R {
    let seed = arg_int(a, 0, 0)?;
    let low = conv::to_uint32(if a.len() > 1 { a[1] } else { Val::int(0) })? as u8;
    let high = conv::to_uint32(if a.len() > 2 { a[2] } else { Val::int(255) })? as u8;
    let ch = if a.len() > 3 { conv::to_uint32(a[3])? } else { 7 };
    let gray = arg_bool(a, 4, false);
    let b = bmp(t)?;
    let tr = b.transparent;
    let mut rng = Lehmer(if seed <= 0 { (1 - seed as i64) as u32 } else { seed as u32 });
    let (w, h) = (b.w, b.h);
    let px = b.data();
    for y in 0..h {
        for x in 0..w {
            let c = if gray {
                let v = rng.range(low, high) as u32;
                let al = if tr && ch & 8 != 0 { rng.range(low, high) as u32 } else { 255 };
                (al << 24) | (v << 16) | (v << 8) | v
            } else {
                let mut pick = |bit: u32| if ch & bit != 0 { rng.range(low, high) as u32 } else { 0 };
                let r = pick(1);
                let g = pick(2);
                let bl = pick(4);
                let al = if tr && ch & 8 != 0 { rng.range(low, high) as u32 } else { 255 };
                (al << 24) | (r << 16) | (g << 8) | bl
            };
            px[(y * w + x) as usize] = premul(c);
        }
    }
    b.touch();
    Ok(Val::UNDEF)
}

// ------------------------------------------------------------------ perlin noise

const RAND_M: i64 = 2147483647;
const RAND_A: i64 = 16807;
const RAND_Q: i64 = 127773;
const RAND_R: i64 = 2836;
const BSZ: usize = 0x100;
const BM: i32 = 0xff;
const PERLIN_N: i32 = 0x1000;

fn setup_seed(mut seed: i64) -> i64 {
    if seed <= 0 {
        seed = -(seed % (RAND_M - 1)) + 1;
    }
    if seed > RAND_M - 1 {
        seed = RAND_M - 1;
    }
    seed
}

fn lrandom(seed: i64) -> i64 {
    let mut r = RAND_A * (seed % RAND_Q) - RAND_R * (seed / RAND_Q);
    if r <= 0 {
        r += RAND_M;
    }
    r
}

#[derive(Clone, Copy)]
struct Stitch {
    width: i32,
    height: i32,
    wrap_x: i32,
    wrap_y: i32,
}

struct Turbulence {
    lattice: [i32; BSZ + BSZ + 2],
    gradient: Box<[[[f64; 2]; BSZ + BSZ + 2]; 4]>,
}

fn s_curve(t: f64) -> f64 {
    t * t * (3.0 - 2.0 * t)
}

fn lerp(t: f64, a: f64, b: f64) -> f64 {
    a + t * (b - a)
}

impl Turbulence {
    fn new(seed: i64) -> Turbulence {
        let mut lattice = [0i32; BSZ + BSZ + 2];
        let mut gradient = Box::new([[[0f64; 2]; BSZ + BSZ + 2]; 4]);
        let mut seed = setup_seed(seed);
        for k in 0..4 {
            for i in 0..BSZ {
                lattice[i] = i as i32;
                for j in 0..2 {
                    seed = lrandom(seed);
                    gradient[k][i][j] = ((seed % (BSZ + BSZ) as i64) - BSZ as i64) as f64 / BSZ as f64;
                }
                let s = libm::sqrt(gradient[k][i][0] * gradient[k][i][0] + gradient[k][i][1] * gradient[k][i][1]);
                gradient[k][i][0] /= s;
                gradient[k][i][1] /= s;
            }
        }
        for i in (1..BSZ).rev() {
            let k = lattice[i];
            seed = lrandom(seed);
            let j = (seed % BSZ as i64) as usize;
            lattice[i] = lattice[j];
            lattice[j] = k;
        }
        for i in 0..BSZ + 2 {
            lattice[BSZ + i] = lattice[i];
            for k in 0..4 {
                gradient[k][BSZ + i] = gradient[k][i];
            }
        }
        Turbulence { lattice, gradient }
    }

    fn noise2(&self, ch: usize, v: (f64, f64), st: Option<Stitch>) -> f64 {
        let t = v.0 + PERLIN_N as f64;
        let mut bx0 = t as i32;
        let mut bx1 = bx0 + 1;
        let rx0 = t - (t as i32) as f64;
        let rx1 = rx0 - 1.0;
        let t = v.1 + PERLIN_N as f64;
        let mut by0 = t as i32;
        let mut by1 = by0 + 1;
        let ry0 = t - (t as i32) as f64;
        let ry1 = ry0 - 1.0;
        if let Some(s) = st {
            if bx0 >= s.wrap_x {
                bx0 -= s.width;
            }
            if bx1 >= s.wrap_x {
                bx1 -= s.width;
            }
            if by0 >= s.wrap_y {
                by0 -= s.height;
            }
            if by1 >= s.wrap_y {
                by1 -= s.height;
            }
        }
        let (bx0, bx1, by0, by1) = (bx0 & BM, bx1 & BM, by0 & BM, by1 & BM);
        let i = self.lattice[bx0 as usize];
        let j = self.lattice[bx1 as usize];
        let b00 = self.lattice[(i + by0) as usize] as usize;
        let b10 = self.lattice[(j + by0) as usize] as usize;
        let b01 = self.lattice[(i + by1) as usize] as usize;
        let b11 = self.lattice[(j + by1) as usize] as usize;
        let sx = s_curve(rx0);
        let sy = s_curve(ry0);
        let g = &self.gradient[ch];
        let a = lerp(sx, rx0 * g[b00][0] + ry0 * g[b00][1], rx1 * g[b10][0] + ry0 * g[b10][1]);
        let b = lerp(sx, rx0 * g[b01][0] + ry1 * g[b01][1], rx1 * g[b11][0] + ry1 * g[b11][1]);
        lerp(sy, a, b)
    }

    #[allow(clippy::too_many_arguments)]
    fn turbulence(&self, ch: usize, p: (f64, f64), mut freq: (f64, f64), octaves: usize, fractal: bool, stitch: bool, size: (f64, f64), offsets: &[(f64, f64)]) -> f64 {
        let mut st = None;
        if stitch {
            if freq.0 != 0.0 {
                let lo = (size.0 * freq.0).floor() / size.0;
                let hi = (size.0 * freq.0).ceil() / size.0;
                freq.0 = if freq.0 / lo < hi / freq.0 { lo } else { hi };
            }
            if freq.1 != 0.0 {
                // Flash uses the x frequency here (kept for compatibility)
                let lo = (size.1 * freq.0).floor() / size.1;
                let hi = (size.1 * freq.1).ceil() / size.1;
                freq.1 = if freq.1 / lo < hi / freq.1 { lo } else { hi };
            }
            let w = (size.0 * freq.0 + 0.5) as i32;
            let h = (size.1 * freq.1 + 0.5) as i32;
            st = Some(Stitch { width: w, height: h, wrap_x: PERLIN_N + w, wrap_y: PERLIN_N + h });
        }
        let mut sum = 0.0;
        let mut ratio = 1.0;
        for o in 0..octaves {
            let off = offsets.get(o).copied().unwrap_or((0.0, 0.0));
            let v = ((p.0 + off.0) * freq.0 * ratio, (p.1 + off.1) * freq.1 * ratio);
            let n = self.noise2(ch, v, st);
            sum += if fractal { n } else { n.abs() } / ratio;
            ratio *= 2.0;
            if let Some(s) = &mut st {
                s.width *= 2;
                s.wrap_x = 2 * s.wrap_x - PERLIN_N;
                s.height *= 2;
                s.wrap_y = 2 * s.wrap_y - PERLIN_N;
            }
        }
        sum
    }
}

fn perlin_noise(t: Val, a: &[Val]) -> R {
    let base = (arg_num(a, 0, 0.0)?, arg_num(a, 1, 0.0)?);
    let octaves = arg_int(a, 2, 1)?.clamp(0, 64) as usize;
    let seed = arg_num(a, 3, 0.0)? as i64;
    let stitch = arg_bool(a, 4, false);
    let fractal = arg_bool(a, 5, false);
    let ch = if a.len() > 6 { conv::to_uint32(a[6])? } else { 7 };
    let gray = arg_bool(a, 7, false);
    let mut offsets = Vec::new();
    if let Some(ObjKind::Array(items)) = arg(a, 8).as_obj().map(|o| &o.kind) {
        for v in items.clone() {
            offsets.push(geom::point_of(v)?.unwrap_or((0.0, 0.0)));
        }
    }
    let b = bmp(t)?;
    let tr = b.transparent;
    let (w, h) = (b.w, b.h);
    let turb = Turbulence::new(seed);
    let freq = (if base.0 == 0.0 { 0.0 } else { 1.0 / base.0 }, if base.1 == 0.0 { 0.0 } else { 1.0 / base.1 });
    let size = (w as f64, h as f64);
    let px = b.data();
    for y in 0..h {
        for x in 0..w {
            let p = (x as f64, y as f64);
            let mut n = [0f64; 4];
            if gray {
                n[0] = turb.turbulence(0, p, freq, octaves, fractal, stitch, size, &offsets);
                n[1] = n[0];
                n[2] = n[0];
                n[3] = if ch & 8 != 0 { turb.turbulence(1, p, freq, octaves, fractal, stitch, size, &offsets) } else { 1.0 };
            } else {
                let mut channel = 0;
                for (c, v) in n.iter_mut().enumerate() {
                    *v = if c == 3 { 1.0 } else { -1.0 };
                    if ch & (1 << c) != 0 {
                        *v = turb.turbulence(channel, p, freq, octaves, fractal, stitch, size, &offsets);
                        channel += 1;
                    }
                }
            }
            let conv8 = |v: f64| -> u32 {
                let f = if fractal { ((v * 255.0 + 255.0) + 0.5) / 2.0 } else { v * 255.0 + 0.5 };
                // saturating float to u8, as Rust's `as u8`
                f as u8 as u32
            };
            let al = if tr { conv8(n[3]) } else { 255 };
            px[(y * w + x) as usize] = premul((al << 24) | (conv8(n[0]) << 16) | (conv8(n[1]) << 8) | conv8(n[2]));
        }
    }
    b.touch();
    Ok(Val::UNDEF)
}

// ------------------------------------------------------------------ region operations

/// Source pixels of `src_v` in a rectangle, copied first (the source and
/// the destination may be the same bitmap).
fn read_region(src: &mut BmpData, sx: i32, sy: i32, w: i32, h: i32) -> Vec<Option<u32>> {
    let mut out = Vec::with_capacity((w.max(0) * h.max(0)) as usize);
    for y in 0..h {
        for x in 0..w {
            out.push(src.get(sx + x, sy + y));
        }
    }
    out
}

fn threshold(t: Val, a: &[Val]) -> R {
    let src_v = arg(a, 0);
    if src_v.is_nullish() {
        return Err(null_arg("sourceBitmapData"));
    }
    let (sx, sy, sw, sh) = rect_arg(a, 1, "sourceRect")?;
    let (dx, dy) = point_arg(a, 2, "destPoint")?;
    let op = arg_string(a, 3)?;
    let thr = color_arg(a, 4)?;
    let color = if a.len() > 5 { color_arg(a, 5)? } else { 0 };
    let mask = if a.len() > 6 { color_arg(a, 6)? } else { 0xFFFF_FFFF };
    let copy = arg_bool(a, 7, false);
    let cmp: fn(u32, u32) -> bool = match op.as_str() {
        "<" => |a, b| a < b,
        "<=" => |a, b| a <= b,
        ">" => |a, b| a > b,
        ">=" => |a, b| a >= b,
        "==" => |a, b| a == b,
        "!=" => |a, b| a != b,
        _ => return Err(throw_error(ErrKind::Argument, "Error #2005: Parameter 0 is of the incorrect type.")),
    };
    let (sx, sy, sw, sh) = (sx as i32, sy as i32, sw as i32, sh as i32);
    let src = read_region(bmp(src_v)?, sx, sy, sw, sh);
    let dst = bmp(t)?;
    let opaque = !dst.transparent;
    let fill = premul(if opaque { color | 0xFF00_0000 } else { color });
    let mut n = 0u32;
    for y in 0..sh {
        for x in 0..sw {
            let Some(s) = src[(y * sw + x) as usize] else { continue };
            let (px, py) = (dx as i32 + x, dy as i32 + y);
            if dst.get(px, py).is_none() {
                continue;
            }
            if cmp(unmul(s) & mask, thr & mask) {
                dst.put(px, py, fill);
                n += 1;
            } else if copy {
                dst.put(px, py, if opaque { s | 0xFF00_0000 } else { s });
            }
        }
    }
    dst.touch_rect(dx as i32, dy as i32, dx as i32 + sw, dy as i32 + sh);
    Ok(Val::uint(n))
}

fn merge(t: Val, a: &[Val]) -> R {
    let src_v = arg(a, 0);
    if src_v.is_nullish() {
        return Err(null_arg("sourceBitmapData"));
    }
    let (sx, sy, sw, sh) = rect_arg(a, 1, "sourceRect")?;
    let (dx, dy) = point_arg(a, 2, "destPoint")?;
    let m = [color_arg(a, 3)?, color_arg(a, 4)?, color_arg(a, 5)?, color_arg(a, 6)?];
    let (sx, sy, sw, sh) = (sx as i32, sy as i32, sw as i32, sh as i32);
    let src = read_region(bmp(src_v)?, sx, sy, sw, sh);
    let dst = bmp(t)?;
    let opaque = !dst.transparent;
    for y in 0..sh {
        for x in 0..sw {
            let Some(s) = src[(y * sw + x) as usize] else { continue };
            let (px, py) = (dx as i32 + x, dy as i32 + y);
            let Some(d) = dst.get(px, py) else { continue };
            let (s, d) = (unmul(s), unmul(d));
            let mut out = 0u32;
            for (i, sh) in [16u32, 8, 0, 24].into_iter().enumerate() {
                let k = m[i].min(256);
                let v = (((s >> sh) & 0xFF) * k + ((d >> sh) & 0xFF) * (256 - k)) >> 8;
                out |= v.min(255) << sh;
            }
            if opaque {
                out |= 0xFF00_0000;
            }
            dst.put(px, py, premul(out));
        }
    }
    dst.touch_rect(dx as i32, dy as i32, dx as i32 + sw, dy as i32 + sh);
    Ok(Val::UNDEF)
}

fn table(v: Val) -> RF<Option<Vec<u32>>> {
    let items = match v.as_obj().map(|o| &o.kind) {
        Some(ObjKind::Array(x)) => x.clone(),
        _ => return Ok(None),
    };
    let mut t = vec![0u32; 256];
    for (i, x) in items.into_iter().take(256).enumerate() {
        t[i] = conv::to_uint32(x)?;
    }
    Ok(Some(t))
}

fn palette_map(t: Val, a: &[Val]) -> R {
    let src_v = arg(a, 0);
    if src_v.is_nullish() {
        return Err(null_arg("sourceBitmapData"));
    }
    let (sx, sy, sw, sh) = rect_arg(a, 1, "sourceRect")?;
    let (dx, dy) = point_arg(a, 2, "destPoint")?;
    let tabs = [table(arg(a, 3))?, table(arg(a, 4))?, table(arg(a, 5))?, table(arg(a, 6))?];
    let shifts = [16u32, 8, 0, 24];
    let (sx, sy, sw, sh) = (sx as i32, sy as i32, sw as i32, sh as i32);
    let src = read_region(bmp(src_v)?, sx, sy, sw, sh);
    let dst = bmp(t)?;
    let opaque = !dst.transparent;
    for y in 0..sh {
        for x in 0..sw {
            let Some(s) = src[(y * sw + x) as usize] else { continue };
            let (px, py) = (dx as i32 + x, dy as i32 + y);
            if dst.get(px, py).is_none() {
                continue;
            }
            let s = unmul(s);
            let mut out = 0u32;
            for (tab, sh) in tabs.iter().zip(shifts) {
                let c = (s >> sh) & 0xFF;
                out = out.wrapping_add(match tab {
                    Some(t) => t[c as usize],
                    None => c << sh,
                });
            }
            if opaque {
                out |= 0xFF00_0000;
            }
            dst.put(px, py, premul(out));
        }
    }
    dst.touch_rect(dx as i32, dy as i32, dx as i32 + sw, dy as i32 + sh);
    Ok(Val::UNDEF)
}

// ------------------------------------------------------------------ hitTest

fn alpha_at(b: &mut BmpData, x: i32, y: i32) -> Option<u32> {
    b.get(x, y).map(|c| if b.transparent { c >> 24 } else { 255 })
}

fn hit_test(t: Val, a: &[Val]) -> R {
    let (fx, fy) = point_arg(a, 0, "firstPoint")?;
    let (fx, fy) = (fx as i32, fy as i32);
    let t1 = conv::to_uint32(arg(a, 1))?;
    let other = arg(a, 2);
    if other.is_nullish() {
        return Err(null_arg("secondObject"));
    }
    let b = bmp(t)?;
    let o = other.as_obj().unwrap();
    let class = o.class();
    if class.is_subclass_of(cls().point) {
        let (x, y) = geom::point_of(other)?.unwrap();
        let hit = alpha_at(b, x as i32 - fx, y as i32 - fy).is_some_and(|al| al >= t1);
        return Ok(Val::bool(hit));
    }
    if class.is_subclass_of(cls().rectangle) {
        let (x, y, w, h) = geom::rect_of(other)?.unwrap();
        let (x0, y0) = (x as i32 - fx, y as i32 - fy);
        for yy in y0..y0 + h as i32 {
            for xx in x0..x0 + w as i32 {
                if alpha_at(b, xx, yy).is_some_and(|al| al >= t1) {
                    return Ok(Val::TRUE);
                }
            }
        }
        return Ok(Val::FALSE);
    }
    // another bitmap: a BitmapData, or a Bitmap's data
    let data = match super::display::try_disp(other).map(|d| &d.kind) {
        Some(super::display::DKind::Bitmap { data, .. }) => *data,
        _ => other,
    };
    let (sx, sy) = geom::point_of(arg(a, 3))?.unwrap_or((0.0, 0.0));
    let (sx, sy) = (sx as i32, sy as i32);
    let t2 = if a.len() > 4 { conv::to_uint32(a[4])? } else { 1 };
    let Some(p2) = super::bitmapdata::bmp_ptr(data) else {
        return Err(throw_error(ErrKind::Type, "Error #1034: Type Coercion failed."));
    };
    let b2 = unsafe { &mut *p2 };
    // overlap of the two bitmaps in the common space
    let (x0, y0) = (fx.max(sx), fy.max(sy));
    let (x1, y1) = ((fx + b.w as i32).min(sx + b2.w as i32), (fy + b.h as i32).min(sy + b2.h as i32));
    for y in y0..y1 {
        for x in x0..x1 {
            let a1 = alpha_at(b, x - fx, y - fy).unwrap_or(0);
            let a2 = alpha_at(b2, x - sx, y - sy).unwrap_or(0);
            if a1 >= t1 && a2 >= t2 {
                return Ok(Val::TRUE);
            }
        }
    }
    Ok(Val::FALSE)
}

pub fn install(b: *mut ClassRt) {
    method(b, "noise", noise);
    method(b, "perlinNoise", perlin_noise);
    method(b, "threshold", threshold);
    method(b, "merge", merge);
    method(b, "paletteMap", palette_map);
    method(b, "hitTest", hit_test);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn park_miller_reference_value() {
        // the 10,000th value from seed 1 is 1043618065
        let mut s = 1i64;
        for _ in 0..10_000 {
            s = lrandom(s);
        }
        assert_eq!(s, 1043618065);
        let mut r = Lehmer(1);
        let mut v = 0;
        for _ in 0..10_000 {
            v = r.next();
        }
        assert_eq!(v, 1043618065);
    }
}
