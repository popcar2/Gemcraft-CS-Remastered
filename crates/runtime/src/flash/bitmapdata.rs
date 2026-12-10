//! flash.display.BitmapData: pixel storage and the pixel-level API.
//!
//! Pixels are kept premultiplied (0xAARRGGBB), as Flash keeps them, so the
//! values the game reads back go through the same rounding. Library bitmaps
//! are decoded on first use.

use std::io::Read;

use super::geom::{self, CxForm};
use super::*;
use crate::native_any;
use crate::render::filters::Filter;
use crate::render::raster::IRect;
use crate::swfdata::{lib, BitmapSrc, Char};

pub struct BmpData {
    pub w: u32,
    pub h: u32,
    pub transparent: bool,
    px: Vec<u32>,
    /// library bitmap not decoded yet
    pending: Option<u16>,
    pub disposed: bool,
    pub locked: bool,
    /// bumped on every change (render caches compare it)
    pub version: u64,
}

impl NativeData for BmpData {
    native_any!();
}

impl BmpData {
    pub fn new(w: u32, h: u32, transparent: bool, fill: u32) -> BmpData {
        let c = premul(if transparent { fill } else { fill | 0xFF00_0000 });
        BmpData { w, h, transparent, px: vec![c; (w * h) as usize], pending: None, disposed: false, locked: false, version: 0 }
    }

    /// The pixels, decoding a library bitmap on first access.
    pub fn pixels(&mut self) -> &mut Vec<u32> {
        if let Some(id) = self.pending.take() {
            self.px = decode_symbol(id, self.w, self.h);
        }
        &mut self.px
    }

    /// The pixels as a slice (decoded first if needed).
    pub fn data(&mut self) -> &mut [u32] {
        self.pixels().as_mut_slice()
    }

    /// The pixels without decoding: empty while a library bitmap is pending
    /// (the renderer decodes everything it needs before drawing).
    pub fn px_ref(&self) -> &[u32] {
        &self.px
    }

    pub fn touch(&mut self) {
        self.version = self.version.wrapping_add(1);
    }

    #[inline]
    pub fn get(&mut self, x: i32, y: i32) -> Option<u32> {
        if x < 0 || y < 0 || x as u32 >= self.w || y as u32 >= self.h {
            return None;
        }
        let w = self.w;
        Some(self.pixels()[(y as u32 * w + x as u32) as usize])
    }

    #[inline]
    pub fn put(&mut self, x: i32, y: i32, c: u32) {
        if x < 0 || y < 0 || x as u32 >= self.w || y as u32 >= self.h {
            return;
        }
        let w = self.w;
        self.pixels()[(y as u32 * w + x as u32) as usize] = c;
    }

    /// Integer rectangle clipped to the bitmap: (x0, y0, x1, y1).
    fn clip(&self, x: f64, y: f64, w: f64, h: f64) -> (i32, i32, i32, i32) {
        let x0 = (x as i32).max(0);
        let y0 = (y as i32).max(0);
        let x1 = ((x + w) as i32).min(self.w as i32);
        let y1 = ((y + h) as i32).min(self.h as i32);
        (x0, y0, x1.max(x0), y1.max(y0))
    }
}

// ------------------------------------------------------------------ color math

include!("premul_table.rs");

#[inline]
pub fn premul(c: u32) -> u32 {
    let a = c >> 24;
    if a == 255 {
        return c;
    }
    let f = |v: u32| (v * a + 127) / 255;
    (a << 24) | (f((c >> 16) & 0xFF) << 16) | (f((c >> 8) & 0xFF) << 8) | f(c & 0xFF)
}

#[inline]
pub fn unmul(c: u32) -> u32 {
    let a = c >> 24;
    if a == 255 {
        return c;
    }
    let k = UNMUL[a as usize];
    let f = |v: u32| ((v * k + 0x8000) >> 16).min(255);
    (a << 24) | (f((c >> 16) & 0xFF) << 16) | (f((c >> 8) & 0xFF) << 8) | f(c & 0xFF)
}

/// Premultiplied source over premultiplied destination, with Flash's rounding.
#[inline]
pub fn blend_over(dst: u32, src: u32) -> u32 {
    let inv = 256 - (src >> 24);
    let ch = |s: u32| {
        let sv = (src >> s) & 0xFF;
        let dv = (dst >> s) & 0xFF;
        ((sv + ((dv * inv) >> 8)).min(255)) << s
    };
    ch(24) | ch(16) | ch(8) | ch(0)
}

// ------------------------------------------------------------------ decoding

fn inflate(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let _ = flate2::read::ZlibDecoder::new(data).read_to_end(&mut out);
    out
}

/// Repair the JPEG quirks SWF files allow and join the shared tables.
fn jpeg_stream(data: &[u8], tables: bool) -> Vec<u8> {
    // some encoders put an extra EOI+SOI pair at the start
    let mut d = data;
    if d.starts_with(&[0xFF, 0xD9, 0xFF, 0xD8]) {
        d = &d[4..];
    }
    let mut out = Vec::with_capacity(d.len() + 1024);
    if tables {
        if let Some(t) = lib().jpeg_tables {
            let mut t = t;
            if t.starts_with(&[0xFF, 0xD9, 0xFF, 0xD8]) {
                t = &t[4..];
            }
            if t.len() > 4 {
                out.extend_from_slice(&t[..t.len() - 2]); // without EOI
                out.extend_from_slice(d.get(2..).unwrap_or(&[])); // without SOI
                return out;
            }
        }
    }
    // a stray EOI+SOI pair in the middle splits tables from the image
    let mut i = 0;
    while i < d.len() {
        if i + 4 <= d.len() && i > 0 && d[i..i + 4] == [0xFF, 0xD9, 0xFF, 0xD8] {
            i += 4;
            continue;
        }
        out.push(d[i]);
        i += 1;
    }
    out
}

fn decode_jpeg(data: &[u8], tables: bool, w: u32, h: u32) -> Option<Vec<u32>> {
    use zune_jpeg::zune_core::bytestream::ZCursor;
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;
    if data.starts_with(b"\x89PNG") || data.starts_with(b"GIF8") {
        not_implemented("PNG/GIF images inside the game file");
        return None;
    }
    let stream = jpeg_stream(data, tables);
    let opts = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut dec = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(&stream[..]), opts);
    let rgb = dec.decode().ok()?;
    let info = dec.info()?;
    let (iw, ih) = (info.width as u32, info.height as u32);
    let mut px = vec![0xFF00_0000u32; (w * h) as usize];
    for y in 0..ih.min(h) {
        for x in 0..iw.min(w) {
            let i = ((y * iw + x) * 3) as usize;
            px[(y * w + x) as usize] =
                0xFF00_0000 | ((rgb[i] as u32) << 16) | ((rgb[i + 1] as u32) << 8) | rgb[i + 2] as u32;
        }
    }
    Some(px)
}

fn decode_symbol(id: u16, w: u32, h: u32) -> Vec<u32> {
    let blank = || vec![0u32; (w * h) as usize];
    let Some(Char::Bitmap(src)) = lib().get(id) else { return blank() };
    match src {
        BitmapSrc::Jpeg { data, alpha, uses_tables, .. } => {
            let mut px = decode_jpeg(data, *uses_tables, w, h).unwrap_or_else(blank);
            if let Some(a) = alpha {
                let a = inflate(a);
                for (i, p) in px.iter_mut().enumerate() {
                    let al = a.get(i).copied().unwrap_or(255) as u32;
                    // the colors are stored premultiplied against the alpha plane
                    *p = (al << 24) | (*p & 0x00FF_FFFF);
                    if al < 255 {
                        let f = |v: u32| (v * al + 127) / 255;
                        let c = *p;
                        *p = (al << 24) | (f((c >> 16) & 0xFF) << 16) | (f((c >> 8) & 0xFF) << 8) | f(c & 0xFF);
                    }
                }
            }
            px
        }
        BitmapSrc::Lossless(l) => decode_lossless(l).unwrap_or_else(blank),
    }
}

fn decode_lossless(l: &swf::DefineBitsLossless<&[u8]>) -> Option<Vec<u32>> {
    let (w, h) = (l.width as usize, l.height as usize);
    let d = inflate(l.data);
    let alpha = l.version >= 2;
    let mut px = vec![0u32; w * h];
    match l.format {
        swf::BitmapFormat::ColorMap8 { num_colors } => {
            let n = num_colors as usize + 1;
            let es = if alpha { 4 } else { 3 };
            let pal: Vec<u32> = (0..n)
                .map(|i| {
                    let p = d.get(i * es..i * es + es).unwrap_or(&[0, 0, 0, 0]);
                    let a = if alpha { p[3] as u32 } else { 255 };
                    // v2 palettes are already premultiplied
                    (a << 24) | ((p[0] as u32) << 16) | ((p[1] as u32) << 8) | p[2] as u32
                })
                .collect();
            let stride = (w + 3) & !3;
            let base = n * es;
            for y in 0..h {
                for x in 0..w {
                    let idx = *d.get(base + y * stride + x)? as usize;
                    px[y * w + x] = pal.get(idx).copied().unwrap_or(0);
                }
            }
        }
        swf::BitmapFormat::Rgb15 => {
            let stride = (w * 2 + 3) & !3;
            for y in 0..h {
                for x in 0..w {
                    let i = y * stride + x * 2;
                    let v = u16::from_be_bytes([*d.get(i)?, *d.get(i + 1)?]) as u32;
                    let ex = |c: u32| (c << 3) | (c >> 2);
                    px[y * w + x] = 0xFF00_0000 | (ex((v >> 10) & 31) << 16) | (ex((v >> 5) & 31) << 8) | ex(v & 31);
                }
            }
        }
        swf::BitmapFormat::Rgb32 => {
            for i in 0..w * h {
                let p = d.get(i * 4..i * 4 + 4)?;
                let a = if alpha { p[0] as u32 } else { 255 };
                px[i] = (a << 24) | ((p[1] as u32) << 16) | ((p[2] as u32) << 8) | p[3] as u32;
            }
        }
    }
    Some(px)
}

// ------------------------------------------------------------------ access

pub fn bmp(v: Val) -> RF<&'static mut BmpData> {
    let o = this_obj(v)?;
    let b = o
        .native_mut::<BmpData>()
        .ok_or_else(|| throw_error(ErrKind::Type, "Error #1034: Type Coercion failed: not a BitmapData."))?;
    let b = unsafe { &mut *(b as *mut BmpData) };
    if b.disposed {
        return Err(throw_error(ErrKind::Argument, "Error #2015: Invalid BitmapData."));
    }
    Ok(b)
}

/// The BitmapData behind a value, if it is a live one.
pub fn bmp_ptr(v: Val) -> Option<*mut BmpData> {
    let b = v.as_obj()?.native_mut::<BmpData>()?;
    if b.disposed {
        None
    } else {
        Some(b as *mut BmpData)
    }
}

/// Decoded pixels of a library bitmap, kept for the whole run.
pub fn symbol_bits(id: u16) -> Option<&'static (u32, u32, Vec<u32>)> {
    use std::sync::{LazyLock, Mutex};
    type Map = rustc_hash::FxHashMap<u16, &'static (u32, u32, Vec<u32>)>;
    static CACHE: LazyLock<Mutex<Map>> = LazyLock::new(Default::default);
    if let Some(b) = CACHE.lock().unwrap().get(&id).copied() {
        return Some(b);
    }
    let Some(Char::Bitmap(b)) = lib().get(id) else { return None };
    let (w, h) = b.size();
    let v: &'static (u32, u32, Vec<u32>) = Box::leak(Box::new((w, h, decode_symbol(id, w, h))));
    Some(*CACHE.lock().unwrap().entry(id).or_insert(v))
}

pub fn size_of(v: Val) -> Option<(u32, u32)> {
    let b = v.as_obj()?.native::<BmpData>()?;
    if b.disposed {
        None
    } else {
        Some((b.w, b.h))
    }
}

/// A BitmapData holding a library bitmap (decoded when first used).
pub fn from_symbol(id: u16) -> R {
    let (w, h) = match lib().get(id) {
        Some(Char::Bitmap(b)) => b.size(),
        _ => (0, 0),
    };
    let class = super::display::linked_class(id)?.unwrap_or(cls().bitmap_data);
    let class = if unsafe { (*class).is_subclass_of(cls().bitmap_data) } { class } else { cls().bitmap_data };
    let o = vm().alloc(class, ObjKind::Native(Box::new(symbol_data(id, w, h))));
    Ok(Val::obj(o))
}

fn symbol_data(id: u16, w: u32, h: u32) -> BmpData {
    let mut b = BmpData::new(0, 0, true, 0);
    b.w = w;
    b.h = h;
    b.pending = Some(id);
    b
}

fn alloc_bmp(_: *mut ClassRt) -> ObjKind {
    ObjKind::Native(Box::new(BmpData::new(0, 0, true, 0)))
}

pub(super) fn color_arg(a: &[Val], i: usize) -> RF<u32> {
    conv::to_uint32(arg(a, i))
}

fn ctor(t: Val, a: &[Val]) -> R {
    let o = this_obj(t)?;
    // a game class linked to a library bitmap ignores the size arguments
    let sym = {
        let mut k = o.class;
        let mut found = None;
        while !k.is_null() && unsafe { (*k).abc_index.is_some() } {
            if let Some(&id) = lib().class_symbol.get(unsafe { &(*k).full_name }) {
                found = Some(id);
                break;
            }
            k = unsafe { (*k).sup };
        }
        found
    };
    let d = o.native_mut::<BmpData>().unwrap();
    if let Some(id) = sym {
        if let Some(Char::Bitmap(b)) = lib().get(id) {
            let (w, h) = b.size();
            *d = symbol_data(id, w, h);
            return Ok(Val::UNDEF);
        }
    }
    let w = arg_int(a, 0, 0)?;
    let h = arg_int(a, 1, 0)?;
    let transparent = arg_bool(a, 2, true);
    let fill = if a.len() > 3 { color_arg(a, 3)? } else { 0xFFFF_FFFF };
    if w <= 0 || h <= 0 || w > 8191 || h > 8191 || (w as i64) * (h as i64) > 16_777_215 {
        if std::env::var_os("GCCS_TRACE_ERRORS").is_some() {
            eprintln!("[trace] new BitmapData({w}, {h}) of {}", o.class().full_name);
        }
        return Err(throw_error(ErrKind::Argument, "Error #2015: Invalid BitmapData."));
    }
    *d = BmpData::new(w as u32, h as u32, transparent, fill);
    Ok(Val::UNDEF)
}

pub(super) fn rect_arg(a: &[Val], i: usize, name: &str) -> RF<(f64, f64, f64, f64)> {
    geom::rect_of(arg(a, i))?.ok_or_else(|| null_arg(name))
}

pub(super) fn point_arg(a: &[Val], i: usize, name: &str) -> RF<(f64, f64)> {
    geom::point_of(arg(a, i))?.ok_or_else(|| null_arg(name))
}

fn copy_pixels(t: Val, a: &[Val]) -> R {
    let src_v = arg(a, 0);
    if src_v.is_nullish() {
        return Err(null_arg("sourceBitmapData"));
    }
    let (sx, sy, sw, sh) = rect_arg(a, 1, "sourceRect")?;
    let (dx, dy) = point_arg(a, 2, "destPoint")?;
    let alpha_v = arg(a, 3);
    let alpha_pt = geom::point_of(arg(a, 4))?.unwrap_or((0.0, 0.0));
    let merge = arg_bool(a, 5, false);
    let dst = bmp(t)?;
    let src = bmp(src_v)?;
    let (sx, sy, dx, dy) = (sx as i32, sy as i32, dx as i32, dy as i32);
    let (sw, sh) = (sw as i32, sh as i32);
    // copy through a buffer: source and destination may be the same bitmap
    let mut buf = Vec::with_capacity((sw.max(0) * sh.max(0)) as usize);
    for y in 0..sh {
        for x in 0..sw {
            buf.push(src.get(sx + x, sy + y));
        }
    }
    let src_transparent = src.transparent;
    let mut alpha = if alpha_v.is_nullish() { None } else { Some(bmp(alpha_v)?) };
    let (ax, ay) = (alpha_pt.0 as i32, alpha_pt.1 as i32);
    let dst_transparent = dst.transparent;
    for y in 0..sh {
        for x in 0..sw {
            let Some(mut c) = buf[(y * sw + x) as usize] else { continue };
            if let Some(ab) = alpha.as_deref_mut() {
                let m = ab.get(ax + x, ay + y).map(|p| p >> 24).unwrap_or(0);
                let f = |v: u32| (v * m + 127) / 255;
                c = (f(c >> 24) << 24) | (f((c >> 16) & 0xFF) << 16) | (f((c >> 8) & 0xFF) << 8) | f(c & 0xFF);
            }
            let (px, py) = (dx + x, dy + y);
            let out = if merge && (src_transparent || alpha.is_some()) {
                match dst.get(px, py) {
                    Some(d) => blend_over(d, c),
                    None => continue,
                }
            } else {
                c
            };
            dst.put(px, py, if dst_transparent { out } else { out | 0xFF00_0000 });
        }
    }
    dst.touch();
    Ok(Val::UNDEF)
}

fn color_bounds(t: Val, a: &[Val]) -> R {
    let mask = color_arg(a, 0)?;
    let color = color_arg(a, 1)?;
    let find = arg_bool(a, 2, true);
    let b = bmp(t)?;
    let (w, h) = (b.w as i32, b.h as i32);
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, -1, -1);
    for y in 0..h {
        for x in 0..w {
            let c = unmul(b.get(x, y).unwrap());
            if ((c & mask) == color) == find {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
        }
    }
    Ok(if x1 < 0 {
        geom::new_rect(0.0, 0.0, 0.0, 0.0)
    } else {
        geom::new_rect(x0 as f64, y0 as f64, (x1 - x0 + 1) as f64, (y1 - y0 + 1) as f64)
    })
}

fn color_transform(t: Val, a: &[Val]) -> R {
    let (x, y, w, h) = rect_arg(a, 0, "rect")?;
    let ct: CxForm = geom::cxform_of(arg(a, 1))?.ok_or_else(|| null_arg("colorTransform"))?;
    let b = bmp(t)?;
    let (x0, y0, x1, y1) = b.clip(x, y, w, h);
    let transparent = b.transparent;
    for py in y0..y1 {
        for px in x0..x1 {
            let c = unmul(b.get(px, py).unwrap());
            let ch = |s: u32, i: usize| -> u32 {
                let v = ((c >> s) & 0xFF) as f64 * ct.mul[i] + ct.add[i];
                (v.clamp(0.0, 255.0) as u32) << s
            };
            let mut n = ch(16, 0) | ch(8, 1) | ch(0, 2) | ch(24, 3);
            if !transparent {
                n |= 0xFF00_0000;
            }
            b.put(px, py, premul(n));
        }
    }
    b.touch();
    Ok(Val::UNDEF)
}

fn channel_shift(ch: u32) -> Option<u32> {
    match ch {
        1 => Some(16),
        2 => Some(8),
        4 => Some(0),
        8 => Some(24),
        _ => None,
    }
}

fn copy_channel(t: Val, a: &[Val]) -> R {
    let src_v = arg(a, 0);
    if src_v.is_nullish() {
        return Err(null_arg("sourceBitmapData"));
    }
    let (sx, sy, sw, sh) = rect_arg(a, 1, "sourceRect")?;
    let (dx, dy) = point_arg(a, 2, "destPoint")?;
    let (Some(ss), Some(ds)) = (channel_shift(conv::to_uint32(arg(a, 3))?), channel_shift(conv::to_uint32(arg(a, 4))?))
    else {
        return Ok(Val::UNDEF);
    };
    let src = bmp(src_v)?;
    let mut buf = Vec::new();
    for y in 0..sh as i32 {
        for x in 0..sw as i32 {
            buf.push(src.get(sx as i32 + x, sy as i32 + y).map(|c| (unmul(c) >> ss) & 0xFF));
        }
    }
    let dst = bmp(t)?;
    if ds == 24 && !dst.transparent {
        return Ok(Val::UNDEF);
    }
    let sw = sw as i32;
    for y in 0..sh as i32 {
        for x in 0..sw {
            let Some(v) = buf[(y * sw + x) as usize] else { continue };
            let (px, py) = (dx as i32 + x, dy as i32 + y);
            if let Some(c) = dst.get(px, py) {
                let u = unmul(c);
                let n = (u & !(0xFF << ds)) | (v << ds);
                dst.put(px, py, premul(n));
            }
        }
    }
    dst.touch();
    Ok(Val::UNDEF)
}

fn blend_arg(v: Val) -> RF<u8> {
    if v.is_nullish() {
        return Ok(0);
    }
    Ok(super::misc::blend_code(&conv::to_rust_string(v)?).unwrap_or(0))
}

fn draw(t: Val, a: &[Val]) -> R {
    let source = arg(a, 0);
    if source.is_nullish() {
        return Err(null_arg("source"));
    }
    let matrix = geom::matrix_of(arg(a, 1))?.unwrap_or(geom::Mat::IDENTITY);
    let cx = geom::cxform_of(arg(a, 2))?.unwrap_or(CxForm::IDENTITY);
    let mode = blend_arg(arg(a, 3))?;
    let clip = geom::rect_of(arg(a, 4))?;
    let smoothing = arg_bool(a, 5, false);
    let dst = bmp(t)?;
    let (w, h, transparent) = (dst.w as i32, dst.h as i32, dst.transparent);
    let clip = match clip {
        Some((x, y, cw, ch)) => IRect { x0: x.round() as i32, y0: y.round() as i32, x1: (x + cw).round() as i32, y1: (y + ch).round() as i32 },
        None => IRect::wh(w, h),
    };
    let px = dst.data();
    crate::render::draw_into(px, w, h, source, &matrix, &cx, mode, clip, smoothing);
    if !transparent {
        for p in px.iter_mut() {
            *p |= 0xFF00_0000;
        }
    }
    dst.touch();
    Ok(Val::UNDEF)
}

fn filter_arg(v: Val) -> RF<Filter> {
    if v.is_nullish() {
        return Err(null_arg("filter"));
    }
    crate::render::filters::from_val(v)
        .ok_or_else(|| throw_error(ErrKind::Type, "Error #1034: Type Coercion failed: not a supported BitmapFilter."))
}

fn apply_filter(t: Val, a: &[Val]) -> R {
    let src_v = arg(a, 0);
    if src_v.is_nullish() {
        return Err(null_arg("sourceBitmapData"));
    }
    let (sx, sy, sw, sh) = rect_arg(a, 1, "sourceRect")?;
    let (dx, dy) = point_arg(a, 2, "destPoint")?;
    let f = filter_arg(arg(a, 3))?;
    let (ml, mt, mr, mb) = f.margins();
    let (ml, mt, mr, mb) = (ml.ceil() as i32, mt.ceil() as i32, mr.ceil() as i32, mb.ceil() as i32);
    let (sx, sy, sw, sh) = (sx as i32, sy as i32, sw.max(0.0) as i32, sh.max(0.0) as i32);
    let (lw, lh) = (sw + ml + mr, sh + mt + mb);
    if sw == 0 || sh == 0 || (lw as i64) * (lh as i64) > 64 * 1024 * 1024 {
        return Ok(Val::UNDEF);
    }
    let src = bmp(src_v)?;
    let mut layer = vec![0u32; (lw * lh) as usize];
    for y in 0..sh {
        for x in 0..sw {
            if let Some(c) = src.get(sx + x, sy + y) {
                layer[((y + mt) * lw + x + ml) as usize] = c;
            }
        }
    }
    crate::render::filters::apply(&f, &mut layer, lw as usize, lh as usize);
    let dst = bmp(t)?;
    let opaque = !dst.transparent;
    let (ox, oy) = (dx as i32 - ml, dy as i32 - mt);
    for y in 0..lh {
        for x in 0..lw {
            let c = layer[(y * lw + x) as usize];
            dst.put(ox + x, oy + y, if opaque { c | 0xFF00_0000 } else { c });
        }
    }
    dst.touch();
    Ok(Val::UNDEF)
}

fn generate_filter_rect(_t: Val, a: &[Val]) -> R {
    let (x, y, w, h) = rect_arg(a, 0, "sourceRect")?;
    let f = filter_arg(arg(a, 1))?;
    let (l, t, r, b) = f.margins();
    Ok(geom::new_rect(x - l, y - t, w + l + r, h + t + b))
}

pub fn install(c: &mut Classes) {
    let b = define_class("flash.display", "BitmapData", vm().core.object);
    c.bitmap_data = b;
    unsafe {
        (*b).alloc = Some(alloc_bmp);
        (*b).native_ctor = Some(ctor);
    }
    getter(b, "width", |t, _| Ok(Val::int(bmp(t)?.w as i32)));
    getter(b, "height", |t, _| Ok(Val::int(bmp(t)?.h as i32)));
    getter(b, "transparent", |t, _| Ok(Val::bool(bmp(t)?.transparent)));
    getter(b, "rect", |t, _| {
        let b = bmp(t)?;
        Ok(geom::new_rect(0.0, 0.0, b.w as f64, b.h as f64))
    });
    method(b, "getPixel", |t, a| {
        let (x, y) = (arg_int(a, 0, 0)?, arg_int(a, 1, 0)?);
        Ok(Val::uint(bmp(t)?.get(x, y).map(|c| unmul(c) & 0xFF_FFFF).unwrap_or(0)))
    });
    method(b, "getPixel32", |t, a| {
        let (x, y) = (arg_int(a, 0, 0)?, arg_int(a, 1, 0)?);
        let b = bmp(t)?;
        let tr = b.transparent;
        Ok(Val::uint(b.get(x, y).map(|c| if tr { unmul(c) } else { c | 0xFF00_0000 }).unwrap_or(0)))
    });
    method(b, "setPixel", |t, a| {
        let (x, y) = (arg_int(a, 0, 0)?, arg_int(a, 1, 0)?);
        let c = color_arg(a, 2)? & 0xFF_FFFF;
        let b = bmp(t)?;
        if let Some(old) = b.get(x, y) {
            let alpha = unmul(old) & 0xFF00_0000;
            b.put(x, y, premul(alpha | c));
            b.touch();
        }
        Ok(Val::UNDEF)
    });
    method(b, "setPixel32", |t, a| {
        let (x, y) = (arg_int(a, 0, 0)?, arg_int(a, 1, 0)?);
        let mut c = color_arg(a, 2)?;
        let b = bmp(t)?;
        if !b.transparent {
            c |= 0xFF00_0000;
        }
        b.put(x, y, premul(c));
        b.touch();
        Ok(Val::UNDEF)
    });
    method(b, "fillRect", |t, a| {
        let (x, y, w, h) = rect_arg(a, 0, "rect")?;
        let mut c = color_arg(a, 1)?;
        let b = bmp(t)?;
        if !b.transparent {
            c |= 0xFF00_0000;
        }
        let c = premul(c);
        let (x0, y0, x1, y1) = b.clip(x, y, w, h);
        let bw = b.w;
        let px = b.pixels();
        for py in y0..y1 {
            let row = (py as u32 * bw) as usize;
            px[row + x0 as usize..row + x1 as usize].fill(c);
        }
        b.touch();
        Ok(Val::UNDEF)
    });
    method(b, "copyPixels", copy_pixels);
    method(b, "copyChannel", copy_channel);
    method(b, "colorTransform", color_transform);
    method(b, "getColorBoundsRect", color_bounds);
    method(b, "scroll", |t, a| {
        let (dx, dy) = (arg_int(a, 0, 0)?, arg_int(a, 1, 0)?);
        let b = bmp(t)?;
        let old = b.pixels().clone();
        let (w, h) = (b.w as i32, b.h as i32);
        for y in 0..h {
            for x in 0..w {
                let (sx, sy) = (x - dx, y - dy);
                if sx >= 0 && sy >= 0 && sx < w && sy < h {
                    b.put(x, y, old[(sy * w + sx) as usize]);
                }
            }
        }
        b.touch();
        Ok(Val::UNDEF)
    });
    method(b, "floodFill", |t, a| {
        let (x, y) = (arg_int(a, 0, 0)?, arg_int(a, 1, 0)?);
        let mut c = color_arg(a, 2)?;
        let b = bmp(t)?;
        if !b.transparent {
            c |= 0xFF00_0000;
        }
        let c = premul(c);
        let Some(target) = b.get(x, y) else { return Ok(Val::UNDEF) };
        if target == c {
            return Ok(Val::UNDEF);
        }
        let mut stack = vec![(x, y)];
        while let Some((px, py)) = stack.pop() {
            if b.get(px, py) != Some(target) {
                continue;
            }
            b.put(px, py, c);
            stack.extend([(px + 1, py), (px - 1, py), (px, py + 1), (px, py - 1)]);
        }
        b.touch();
        Ok(Val::UNDEF)
    });
    method(b, "clone", |t, _| {
        let src = bmp(t)?;
        let mut n = BmpData::new(0, 0, src.transparent, 0);
        n.w = src.w;
        n.h = src.h;
        if let Some(id) = src.pending {
            n.pending = Some(id);
        } else {
            n.px = src.px.clone();
        }
        Ok(Val::obj(vm().alloc(cls().bitmap_data, ObjKind::Native(Box::new(n)))))
    });
    method(b, "dispose", |t, _| {
        let o = this_obj(t)?;
        if let Some(b) = o.native_mut::<BmpData>() {
            b.px = Vec::new();
            b.pending = None;
            b.w = 0;
            b.h = 0;
            b.disposed = true;
        }
        Ok(Val::UNDEF)
    });
    method(b, "lock", |t, _| {
        bmp(t)?.locked = true;
        Ok(Val::UNDEF)
    });
    method(b, "unlock", |t, _| {
        let b = bmp(t)?;
        b.locked = false;
        b.touch();
        Ok(Val::UNDEF)
    });
    method(b, "getPixels", |t, a| {
        let (x, y, w, h) = rect_arg(a, 0, "rect")?;
        let b = bmp(t)?;
        let (x0, y0, x1, y1) = b.clip(x, y, w, h);
        let mut out = Vec::new();
        for py in y0..y1 {
            for px in x0..x1 {
                out.extend_from_slice(&unmul(b.get(px, py).unwrap()).to_be_bytes());
            }
        }
        let ba = vm().alloc(
            crate::builtins::class_named("flash.utils::ByteArray"),
            ObjKind::ByteArray(crate::builtins::bytearray::ByteArrayData { data: out, ..Default::default() }),
        );
        Ok(Val::obj(ba))
    });
    method(b, "draw", draw);
    method(b, "drawWithQuality", draw);
    method(b, "applyFilter", apply_filter);
    super::bitmapops::install(b);
    method(b, "generateFilterRect", generate_filter_rect);

    let ch = define_class("flash.display", "BitmapDataChannel", vm().core.object);
    for (n, v) in [("RED", 1), ("GREEN", 2), ("BLUE", 4), ("ALPHA", 8)] {
        sconst_int(ch, n, v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premultiply_round_trip() {
        // opaque colors are unchanged
        assert_eq!(unmul(premul(0xFF12_3456)), 0xFF12_3456);
        // half alpha loses precision exactly as Flash does: green 0x80
        // is stored as 0x40 and reads back as 0x7F
        let p = premul(0x80FF_8040);
        assert_eq!(p, 0x8080_4020);
        assert_eq!(unmul(p), 0x80FF_7F40);
        assert_eq!(unmul(0x0000_0000), 0);
    }

    #[test]
    fn blend_over_opaque_source_replaces() {
        assert_eq!(blend_over(0xFF00_00FF, 0xFFFF_0000), 0xFFFF_0000);
        assert_eq!(blend_over(0xFF00_00FF, 0x0000_0000), 0xFF00_00FF);
    }
}
