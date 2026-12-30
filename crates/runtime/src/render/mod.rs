//! The software renderer: draws display objects, vector geometry, text and
//! bitmaps into premultiplied ARGB pixel buffers. It serves both the stage
//! (the window's frame) and BitmapData.draw.
//!
//! Every object is drawn straight into its target unless it needs a layer of
//! its own (filters, a blend mode, a mask); then it is drawn into a buffer
//! that covers its device bounds plus the filters' margins, filtered, masked
//! and composited.

pub mod fcache;
pub mod filters;
pub mod gpu;
pub mod interp;
pub mod lanczos;
pub mod paint;
pub mod png;
pub mod pool;
pub mod raster;
pub mod shape;
pub mod shrink;
pub mod still;
pub mod textfit;
pub mod work;

use crate::flash::bitmapdata::{bmp_ptr, bmp_ptr_lazy, premul, symbol_bits};
use crate::flash::display::{concat_matrix, disp, local_bounds, player, self_bounds, try_disp, DKind};
use crate::flash::geom::{CxForm, Mat, Rect};
use crate::flash::text::font_metrics;
use crate::gc::Val;
use crate::object::Obj;
use crate::swfdata::{lib, Char};

use filters::Filter;
use paint::{blend, over, scale, Bits, Cx, Paint, B_LAYER, B_NORMAL};
use raster::{rasterize, stroke, tp, Cap, IRect, Join, Line, Path, Rule, Scratch, StrokeStyle};
use shape::{BmpRef, CapK, FillSpec, Geom, Item, JoinK, Seg};

/// A new version number, unique across all objects (caches key on an
/// object's address and version, and addresses are reused).
static V: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub fn next_version() -> u64 {
    V.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// next_version() `n` times (n > 0): the last.
pub fn next_versions(n: u64) -> u64 {
    V.fetch_add(n, std::sync::atomic::Ordering::Relaxed) + n - 1
}

// ------------------------------------------------------------------ timing (GCCS_RENDER_STATS)

pub mod stats {
    use std::cell::RefCell;
    thread_local! {
        pub static T: RefCell<[(f64, u32); 15]> = const { RefCell::new([(0.0, 0); 15]) };
    }
    pub const NAMES: [&str; 15] = ["geom", "bitmap-blit", "bitmap-xform", "text", "layer-content", "filters", "composite", "mask", "fill-solid", "fill-gradient", "fill-bitmap", "stroke", "prepare", "draw-render", "objects"];
    pub fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("GCCS_RENDER_STATS").is_some())
    }
    /// The time now, when stats are on (reading the clock is a system call
    /// on some machines).
    #[inline]
    pub fn start() -> Option<u64> {
        if on() {
            Some(crate::clock::ticks())
        } else {
            None
        }
    }
    pub fn add(i: usize, t: Option<u64>) {
        if let Some(t) = t {
            let ms = crate::clock::ticks_to_ms(crate::clock::ticks().wrapping_sub(t));
            T.with(|x| {
                let mut x = x.borrow_mut();
                x[i].0 += ms;
                x[i].1 += 1;
            });
        }
    }
    pub fn reset() {
        T.with(|x| *x.borrow_mut() = [(0.0, 0); 15]);
    }
    pub fn report(frames: u32) {
        if on() {
            T.with(|x| {
                for (i, (ms, n)) in x.borrow().iter().enumerate() {
                    eprintln!("  {:14} {:8.2} ms/frame  {:6} calls/frame", NAMES[i], ms / frames as f64, n / frames);
                }
            });
        }
    }
}

/// A pixel buffer to draw into, with the current clip.
pub struct Target<'a> {
    pub px: &'a mut [u32],
    /// width of the rows held in `px`
    pub w: i32,
    /// first column and row held in `px` (a part of a larger surface)
    pub ox: i32,
    pub oy: i32,
    pub clip: IRect,
}

impl<'a> Target<'a> {
    pub fn new(px: &'a mut [u32], w: i32, h: i32) -> Target<'a> {
        Target { px, w, ox: 0, oy: 0, clip: IRect::wh(w, h) }
    }

    /// A layer buffer holding the pixels of `r`, addressed in coordinates
    /// relative to `origin`. Keeping the origin independent of the clip
    /// keeps results identical however a frame is split into bands.
    pub fn part(px: &'a mut [u32], r: IRect, origin: (i32, i32)) -> Target<'a> {
        let (x0, y0) = (r.x0 - origin.0, r.y0 - origin.1);
        Target { px, w: r.w(), ox: x0, oy: y0, clip: IRect { x0, y0, x1: x0 + r.w(), y1: y0 + r.h() } }
    }

    #[inline]
    fn idx(&self, x: i32, y: i32) -> usize {
        ((y - self.oy) * self.w + x - self.ox) as usize
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// a display-list child: its own transform, visibility, filters...
    Normal,
    /// the object given to BitmapData.draw or used as a mask: drawn with the
    /// given matrix only
    Root,
}

pub struct Renderer {
    scratch: Scratch,
    path: Path,
    strokes: Vec<Line>,
    pts: Vec<(f32, f32)>,
    outline: textfit::Outline,
    /// maps stage coordinates to the target (masks are placed with it)
    pub stage_to_target: Mat,
    /// resolution multiplier for filter sizes and non-scaling strokes
    pub scale: f64,
    /// drawing a mask: every paint is opaque white
    mask_mode: bool,
    /// the target is for display only: bitmaps may be drawn from their
    /// high-resolution copies
    pub hires: bool,
    /// drawing the stage for the output, `scale` times its size: copies
    /// finer than that are averaged, or left out (render::shrink)
    output: bool,
    /// draw the stage interpolated between game frames (render::interp)
    pub interp: bool,
    /// the still-part cache's work for the band being drawn (render::still)
    band: Band,
    /// record the drawing as paths for the GPU instead of rasterizing it
    record: Option<Vec<VPath>>,
    /// gather the drawing as steps for later instead of drawing it
    collect: Option<Collect>,
}

/// A drawing gathered to be drawn later, on another thread: nothing in it
/// refers to display objects, which may change meanwhile.
#[derive(Default)]
struct Collect {
    steps: Vec<Step>,
    /// bitmaps the steps read, each once
    reads: Vec<*mut crate::flash::bitmapdata::BmpData>,
    /// something in it can only be drawn at once (fills with the game's own
    /// bitmaps, layers inside a scroll rectangle)
    failed: bool,
}

impl Collect {
    /// Which of `reads` the bitmap is.
    fn source(&mut self, b: *mut crate::flash::bitmapdata::BmpData) -> usize {
        self.reads.iter().position(|r| *r == b).unwrap_or_else(|| {
            self.reads.push(b);
            self.reads.len() - 1
        })
    }
}

/// Geometry that stays as it is: the library's, or an object's own.
#[derive(Clone)]
pub enum GeomRef {
    Lib(&'static Geom),
    Own(std::sync::Arc<Geom>),
}

impl std::ops::Deref for GeomRef {
    type Target = Geom;
    #[inline]
    fn deref(&self) -> &Geom {
        match self {
            GeomRef::Lib(g) => g,
            GeomRef::Own(g) => g,
        }
    }
}

enum Step {
    Geom { g: GeomRef, m: Mat, cx: Cx, color: Option<u32>, clip: IRect },
    Rect { r: (f64, f64, f64, f64), hole: Option<(f64, f64, f64, f64)>, color: u32, m: Mat, cx: Cx, clip: IRect },
    /// `src`: which of the bitmaps read; `m`: its pixels to the target
    Bits { src: usize, m: Mat, smooth: bool, cx: Cx, mode: u8, clip: IRect },
    /// drawn apart, filtered, masked and put onto the target
    Layer(Box<LayerStep>),
}

/// An object drawn into a layer of its own (render_layered), or the ones a
/// timeline mask cuts (render_clipped).
struct LayerStep {
    /// what is in it, placed relative to the corner of `area`
    steps: Vec<Step>,
    /// what masks it, placed the same way
    mask: Option<Vec<Step>>,
    /// all it can cover, whatever the clip, and how far beyond the clip the
    /// filters look (left, top, right, bottom)
    area: IRect,
    margins: (i32, i32, i32, i32),
    filters: Vec<Filter>,
    cx: Cx,
    mode: u8,
    clip: IRect,
}

/// The part of a layer covering `area` that matters for `clip`.
fn layer_part(area: &IRect, (ml, mt, mr, mb): (i32, i32, i32, i32), clip: &IRect) -> IRect {
    area.intersect(&IRect { x0: clip.x0 - mr, y0: clip.y0 - mb, x1: clip.x1 + ml, y1: clip.y1 + mt })
}

/// Whether a layer of this size is not drawn at all.
fn no_layer(r: &IRect) -> bool {
    r.is_empty() || (r.w() as i64) * (r.h() as i64) > 64 * 1024 * 1024
}

/// How a recorded path is painted (in device space, before any color
/// transform: recorded drawings are an object's own, drawn untransformed).
pub enum VPaint {
    /// premultiplied 0xAARRGGBB
    Solid(u32),
    /// `inv`: device to gradient space
    Gradient { lut: Box<[u32; 256]>, inv: Mat, radial: bool, focal: f64, spread: u8 },
    /// `m`: the bitmap's logical pixels to device space
    Bitmap { src: BmpRef, m: Mat, repeat: bool, smooth: bool },
}

/// A filled outline in device pixels, for the GPU renderer: curves are
/// flattened, strokes outlined; the GPU decides coverage.
pub struct VPath {
    pub lines: Vec<Line>,
    pub rule: Rule,
    pub paint: VPaint,
    /// device pixels it may touch
    pub clip: IRect,
}

/// Where the band being drawn starts from and what it saves (render::still).
/// Paths are child indices from the stage; `stack` is the path of the
/// object being drawn. Objects drawn into layers push `u32::MAX`, so no
/// path matches inside them.
struct Band {
    stack: Vec<u32>,
    /// the band holds the frame as at this point: draw only what follows
    resume: Vec<u32>,
    resumed: bool,
    /// save the band at this point into `sink` (rows `sink_w` wide)
    capture: Vec<u32>,
    captured: bool,
    sink: *mut u32,
    sink_w: i32,
}

impl Default for Band {
    fn default() -> Band {
        Band { stack: Vec::new(), resume: Vec::new(), resumed: true, capture: Vec::new(), captured: true, sink: std::ptr::null_mut(), sink_w: 0 }
    }
}

/// `p` points inside the object at `s`.
fn inside(s: &[u32], p: &[u32]) -> bool {
    p.len() > s.len() && p.starts_with(s)
}

impl Renderer {
    pub fn new(stage_to_target: Mat, scale: f64) -> Renderer {
        Renderer {
            scratch: Scratch::default(),
            path: Path::new(),
            strokes: Vec::new(),
            pts: Vec::new(),
            outline: textfit::Outline::default(),
            stage_to_target,
            scale,
            mask_mode: false,
            hires: false,
            output: false,
            interp: false,
            band: Band::default(),
            record: None,
            collect: None,
        }
    }

    /// Save the band (the frame's target) as it is now.
    fn save(&mut self, t: &Target) {
        let b = &mut self.band;
        b.captured = true;
        if b.sink.is_null() || t.w != b.sink_w || t.ox != 0 {
            b.captured = false;
            return;
        }
        // bands are disjoint rows of the sink
        unsafe { std::ptr::copy_nonoverlapping(t.px.as_ptr(), b.sink.add((t.oy * t.w) as usize), t.px.len()) };
    }

    /// The object at the current path draws nothing in this band: a point
    /// inside it is passed without anything being drawn.
    fn passing(&mut self, t: &Target) {
        if !self.band.captured && inside(&self.band.stack, &self.band.capture) {
            self.save(t);
        }
        if !self.band.resumed && inside(&self.band.stack, &self.band.resume) {
            self.band.resumed = true;
        }
    }

    // -------------------------------------------------------------- geometry

    fn paint<'b>(&self, spec: &FillSpec, m: &Mat, cx: &Cx, color: Option<u32>, target: *const u32, keep: &'b mut Vec<u32>) -> Option<Paint<'b>> {
        if self.mask_mode {
            return Some(Paint::Solid(0xFFFF_FFFF));
        }
        if let Some(c) = color {
            let p = premul(cx.apply_straight(c));
            return if p == 0 { None } else { Some(Paint::Solid(p)) };
        }
        Some(match spec {
            FillSpec::Solid(c) => {
                let p = premul(cx.apply_straight(*c));
                if p == 0 {
                    return None;
                }
                Paint::Solid(p)
            }
            FillSpec::Gradient(g) => Paint::Gradient {
                lut: paint::gradient_lut(g, cx),
                inv: m.mul(&g.matrix).invert(),
                radial: g.radial,
                focal: g.focal,
                spread: g.spread,
            },
            FillSpec::Bitmap { src, matrix, repeat, smooth } => {
                let (px, w, h, k) = bitmap_pixels(src, self.copies())?;
                let inv = m.mul(matrix).mul(&Mat { a: 1.0 / k.0, d: 1.0 / k.1, ..Mat::IDENTITY }).invert();
                if self.shrinks(k, &inv) && (k != (1.0, 1.0) || !*smooth) {
                    return Some(Paint::Shrunk { bits: Bits { px, w, h }, inv, repeat: *repeat, cx: *cx });
                }
                if let (BmpRef::Symbol(id), false) = (src, *repeat) {
                    let (bits, inv) = paint::mip_symbol(*id, Bits { px, w, h }, inv, *smooth);
                    return Some(Paint::Bitmap { bits, inv, repeat: false, smooth: *smooth, lanczos: self.lanczos(*smooth, &inv), cx: *cx });
                }
                // a tiled fill keeps its full-size source (the tile period)
                if let Some((mp, mw, mh, minv)) = if *repeat { None } else { paint::mip_owned(&Bits { px, w, h }, &inv, *smooth) } {
                    *keep = mp;
                    return Some(Paint::Bitmap { bits: Bits { px: &keep[..], w: mw, h: mh }, inv: minv, repeat: false, smooth: *smooth, lanczos: false, cx: *cx });
                }
                let px = if px.as_ptr() == target {
                    *keep = px.to_vec();
                    &keep[..]
                } else {
                    px
                };
                Paint::Bitmap { bits: Bits { px, w, h }, inv, repeat: *repeat, smooth: *smooth, lanczos: self.lanczos(*smooth, &inv), cx: *cx }
            }
        })
    }

    /// The paint of a recorded path (see `paint`).
    fn vpaint(&self, spec: &FillSpec, m: &Mat, cx: &Cx, color: Option<u32>) -> Option<VPaint> {
        if self.mask_mode {
            return Some(VPaint::Solid(0xFFFF_FFFF));
        }
        let solid = |c: u32| {
            let p = premul(cx.apply_straight(c));
            (p != 0).then_some(VPaint::Solid(p))
        };
        if let Some(c) = color {
            return solid(c);
        }
        match spec {
            FillSpec::Solid(c) => solid(*c),
            FillSpec::Gradient(g) => Some(VPaint::Gradient {
                lut: paint::gradient_lut(g, cx),
                inv: m.mul(&g.matrix).invert(),
                radial: g.radial,
                focal: g.focal,
                spread: g.spread,
            }),
            FillSpec::Bitmap { src, matrix, repeat, smooth } => Some(VPaint::Bitmap { src: src.clone(), m: m.mul(matrix), repeat: *repeat, smooth: *smooth }),
        }
    }

    /// Flatten a segment (after `m`) into `pts`, without its start point.
    fn flatten(seg: &Seg, m: &Mat, pts: &mut Vec<(f32, f32)>) {
        match *seg {
            Seg::Line { x1, y1, .. } => pts.push(tp(m, x1, y1)),
            Seg::Quad { x0, y0, cx, cy, x1, y1 } => {
                let (a, c, b) = (tp(m, x0, y0), tp(m, cx, cy), tp(m, x1, y1));
                let n = raster::quad_steps(a.0, a.1, c.0, c.1, b.0, b.1);
                for i in 1..n {
                    let t = i as f32 / n as f32;
                    let u = 1.0 - t;
                    pts.push((u * u * a.0 + 2.0 * u * t * c.0 + t * t * b.0, u * u * a.1 + 2.0 * u * t * c.1 + t * t * b.1));
                }
                pts.push(b);
            }
            Seg::Cubic { x0, y0, c1x, c1y, c2x, c2y, x1, y1 } => {
                let mut p = Path::new();
                let s = tp(m, x0, y0);
                p.move_to(s.0, s.1);
                let (c1, c2, e) = (tp(m, c1x, c1y), tp(m, c2x, c2y), tp(m, x1, y1));
                p.cubic_to(c1.0, c1.1, c2.0, c2.1, e.0, e.1);
                pts.extend(p.lines.iter().map(|l| (l.x1, l.y1)));
                if p.lines.is_empty() {
                    pts.push(e);
                }
            }
        }
    }

    /// Fill `lines` (in self.path or self.strokes) with a paint.
    fn fill_lines(&mut self, use_strokes: bool, rule: Rule, paint: &Paint, t: &mut Target, mode: u8) {
        let lines = if use_strokes { &self.strokes } else { &self.path.lines };
        let w = t.w as usize;
        let (ox, oy) = (t.ox, t.oy);
        let px = &mut *t.px;
        let mut rows = lanczos::Rows::default();
        rasterize(lines, rule, t.clip, &mut self.scratch, |y, x0, cov| {
            if work::cancelled() {
                return;
            }
            let row = (y - oy) as usize * w + (x0 - ox) as usize;
            paint.span(&mut px[row..row + cov.len()], x0, y, cov, mode, &mut rows);
        });
    }

    /// Draw vector geometry. `color` replaces every fill (text glyphs).
    pub fn draw_geom(&mut self, g: &GeomRef, m: &Mat, cx: &Cx, color: Option<u32>, t: &mut Target, mode: u8) {
        if let Some(c) = &mut self.collect {
            // fills with the game's own bitmaps read them as they draw
            let data = |f: &FillSpec| matches!(f, FillSpec::Bitmap { src: BmpRef::Data(_), .. });
            c.failed |= mode != B_NORMAL || g.items.iter().any(|i| match i {
                Item::Fill { spec, .. } => data(spec),
                Item::Stroke { spec, .. } => data(&spec.fill),
            });
            c.steps.push(Step::Geom { g: g.clone(), m: *m, cx: *cx, color, clip: t.clip });
            return;
        }
        // skip geometry outside the clip (bands of a frame see little of it)
        let b = m.transform_rect(&g.bounds);
        let pad = g.fixed_pad * self.scale + 2.0;
        let dev = IRect::cover(b.x0 - pad, b.y0 - pad, b.x1 + pad, b.y1 + pad);
        if dev.intersect(&t.clip).is_empty() {
            return;
        }
        let t0 = stats::start();
        self.draw_geom_inner(g, m, cx, color, t, mode);
        stats::add(0, t0);
    }

    fn draw_geom_inner(&mut self, g: &Geom, m: &Mat, cx: &Cx, color: Option<u32>, t: &mut Target, mode: u8) {
        let target = t.px.as_ptr();
        for item in &g.items {
            match item {
                Item::Fill { spec, rule, edges } => {
                    let rec = self.record.is_some();
                    let vp = if rec {
                        match self.vpaint(spec, m, cx, color) {
                            Some(p) => Some(p),
                            None => continue,
                        }
                    } else {
                        None
                    };
                    let mut keep = Vec::new();
                    let paint = if rec {
                        None
                    } else {
                        match self.paint(spec, m, cx, color, target, &mut keep) {
                            Some(p) => Some(p),
                            None => continue,
                        }
                    };
                    self.path.clear();
                    // edges wholly above or below the clip cannot change
                    // its coverage (bands of a frame skip most of a shape);
                    // a recorded path keeps every edge (the GPU fills it as
                    // triangle fans, which need the whole outline)
                    let (cy0, cy1) = (t.clip.y0 as f64 - 1.0, t.clip.y1 as f64 + 1.0);
                    // small letters are drawn a little heavier
                    let bolder = if color.is_some() { textfit::weight(m) } else { 0.0 };
                    if bolder > 0.0 {
                        self.outline.clear();
                        for e in edges {
                            self.pts.clear();
                            Self::flatten(e, m, &mut self.pts);
                            let (x, y) = e.start();
                            self.outline.edge(tp(m, x, y), &self.pts);
                        }
                        self.outline.grown(bolder, |l| {
                            if l.y0 != l.y1 || (rec && l.x0 != l.x1) {
                                self.path.lines.push(l);
                            }
                        });
                    }
                    for e in if bolder > 0.0 { &[][..] } else { &edges[..] } {
                        let (lo, hi) = e.y_range(m);
                        if !rec && (hi < cy0 || lo > cy1) {
                            continue;
                        }
                        let (sx, sy) = e.start();
                        self.pts.clear();
                        self.pts.push(tp(m, sx, sy));
                        Self::flatten(e, m, &mut self.pts);
                        for w in self.pts.windows(2) {
                            if w[0].1 != w[1].1 || (rec && w[0].0 != w[1].0) {
                                self.path.lines.push(Line { x0: w[0].0, y0: w[0].1, x1: w[1].0, y1: w[1].1 });
                            }
                        }
                    }
                    if let Some(vp) = vp {
                        if !self.path.lines.is_empty() {
                            let lines = self.path.lines.clone();
                            self.record.as_mut().unwrap().push(VPath { lines, rule: *rule, paint: vp, clip: t.clip });
                        }
                        continue;
                    }
                    let paint = paint.unwrap();
                    let t0 = stats::start();
                    self.fill_lines(false, *rule, &paint, t, mode);
                    stats::add(match paint { Paint::Solid(_) => 8, Paint::Gradient { .. } => 9, _ => 10 }, t0);
                }
                Item::Stroke { spec, paths } => {
                    let rec = self.record.is_some();
                    let vp = if rec {
                        match self.vpaint(&spec.fill, m, cx, color) {
                            Some(p) => Some(p),
                            None => continue,
                        }
                    } else {
                        None
                    };
                    let mut keep = Vec::new();
                    let paint = if rec {
                        None
                    } else {
                        match self.paint(&spec.fill, m, cx, color, target, &mut keep) {
                            Some(p) => Some(p),
                            None => continue,
                        }
                    };
                    let (sx, sy) = (libm::hypot(m.a, m.b), libm::hypot(m.c, m.d));
                    let k = match (spec.scale_x, spec.scale_y) {
                        (true, true) => (sx + sy) / 2.0,
                        (true, false) => sx,
                        (false, true) => sy,
                        _ => self.scale,
                    };
                    let width = ((spec.width * k) as f32).max(1.0);
                    let cap = |c: CapK| match c {
                        CapK::Round => Cap::Round,
                        CapK::None => Cap::None,
                        CapK::Square => Cap::Square,
                    };
                    let st = StrokeStyle {
                        width,
                        start_cap: cap(spec.start_cap),
                        end_cap: cap(spec.end_cap),
                        join: match spec.join {
                            JoinK::Round => Join::Round,
                            JoinK::Bevel => Join::Bevel,
                            JoinK::Miter(l) => Join::Miter(l as f32),
                        },
                    };
                    self.strokes.clear();
                    // whole paths outside the clip, with room for wide
                    // joins and caps, are skipped
                    let reach = width as f64 * match st.join {
                        Join::Miter(l) => (l as f64).max(1.5),
                        _ => 1.5,
                    } + 2.0;
                    let (cy0, cy1) = (t.clip.y0 as f64 - reach, t.clip.y1 as f64 + reach);
                    for p in paths {
                        let Some(first) = p.first() else { continue };
                        let (lo, hi) = p.iter().fold((f64::MAX, f64::MIN), |(lo, hi), s| {
                            let (a, b) = s.y_range(m);
                            (lo.min(a), hi.max(b))
                        });
                        if hi < cy0 || lo > cy1 {
                            continue;
                        }
                        let (x, y) = first.start();
                        self.pts.clear();
                        self.pts.push(tp(m, x, y));
                        for s in p {
                            Self::flatten(s, m, &mut self.pts);
                        }
                        let a = self.pts[0];
                        let b = *self.pts.last().unwrap();
                        let closed = (a.0 - b.0).abs() < 1e-3 && (a.1 - b.1).abs() < 1e-3 && self.pts.len() > 2;
                        stroke(&self.pts, closed, &st, &mut self.strokes);
                    }
                    if let Some(vp) = vp {
                        if !self.strokes.is_empty() {
                            let lines = self.strokes.clone();
                            self.record.as_mut().unwrap().push(VPath { lines, rule: Rule::NonZero, paint: vp, clip: t.clip });
                        }
                        continue;
                    }
                    let paint = paint.unwrap();
                    let t0 = stats::start();
                    self.fill_lines(true, Rule::NonZero, &paint, t, mode);
                    stats::add(11, t0);
                }
            }
        }
    }

    /// Fill a local rectangle (minus an inner one, for borders).
    fn fill_rect(&mut self, r: (f64, f64, f64, f64), hole: Option<(f64, f64, f64, f64)>, color: u32, m: &Mat, cx: &Cx, t: &mut Target) {
        if let Some(c) = &mut self.collect {
            c.steps.push(Step::Rect { r, hole, color, m: *m, cx: *cx, clip: t.clip });
            return;
        }
        let p = if self.mask_mode { 0xFFFF_FFFF } else { premul(cx.apply_straight(color)) };
        if p == 0 {
            return;
        }
        self.path.clear();
        for (x, y, w, h) in std::iter::once(r).chain(hole) {
            let a = tp(m, x, y);
            self.path.move_to(a.0, a.1);
            for (px, py) in [(x + w, y), (x + w, y + h), (x, y + h)] {
                let q = tp(m, px, py);
                self.path.line_to(q.0, q.1);
            }
            self.path.close();
        }
        if let Some(rec) = &mut self.record {
            rec.push(VPath { lines: self.path.lines.clone(), rule: Rule::EvenOdd, paint: VPaint::Solid(p), clip: t.clip });
            return;
        }
        self.fill_lines(false, Rule::EvenOdd, &Paint::Solid(p), t, B_NORMAL);
    }

    // -------------------------------------------------------------- leaves

    fn draw_bitmap(&mut self, data: Val, smoothing: bool, snapping: u8, m: &Mat, cx: &Cx, t: &mut Target) {
        if let Some(c) = &mut self.collect {
            let Some(b) = bmp_ptr(data) else { return };
            let b_ = unsafe { &mut *b };
            if self.mask_mode {
                if b_.w > 0 && b_.h > 0 {
                    self.fill_rect((0.0, 0.0, b_.w as f64, b_.h as f64), None, 0xFFFF_FFFF, m, cx, t);
                }
                return;
            }
            if b_.w > 0 && b_.h > 0 {
                let m = match (&b_.hi, self.hires) {
                    (Some(hi), true) => snap(m.mul(&Mat { a: 1.0 / hi.sx, d: 1.0 / hi.sy, ..Mat::IDENTITY }), hi.w, hi.h),
                    _ => *m,
                };
                let src = c.source(b);
                c.steps.push(Step::Bits { src, m, smooth: smoothing, cx: *cx, mode: B_NORMAL, clip: t.clip });
            }
            return;
        }
        let Some(b) = bmp_ptr(data) else { return };
        let b = unsafe { &*b };
        let (w, h) = (b.w, b.h);
        if w == 0 || h == 0 || b.px_ref().len() < (w * h) as usize {
            return;
        }
        if self.mask_mode {
            self.fill_rect((0.0, 0.0, w as f64, h as f64), None, 0xFFFF_FFFF, m, cx, t);
            return;
        }
        // only the part holding pixels is drawn (transparent pixels leave
        // the target as it is, unless the color transform adds alpha)
        let part = match b.content {
            Some([x0, y0, x1, y1]) if cx.add[3] <= 0 => {
                if x0 >= x1 || y0 >= y1 {
                    return;
                }
                // two pixels of margin: smoothing reads neighbours
                let g = 2;
                Some(((x0 - g).max(0), (y0 - g).max(0), (x1 + g).min(w as i32), (y1 + g).min(h as i32)))
            }
            _ => None,
        };
        let (px, w, h, m, k) = match (&b.hi, self.copies()) {
            (Some(hi), true) => (&hi.px[..], hi.w, hi.h, snap(m.mul(&Mat { a: 1.0 / hi.sx, d: 1.0 / hi.sy, ..Mat::IDENTITY }), hi.w, hi.h), (hi.sx, hi.sy)),
            _ => (b.px_ref(), w, h, *m, (1.0, 1.0)),
        };
        // the part in the pixels drawn from (a copy's are finer)
        let part = match part {
            Some((x0, y0, x1, y1)) => {
                let f = |v: i32, s: f64, n: u32, up: bool| ((if up { (v as f64 * s).ceil() } else { (v as f64 * s).floor() }) as i32).clamp(0, n as i32);
                IRect { x0: f(x0, k.0, w, false), y0: f(y0, k.1, h, false), x1: f(x1, k.0, w, true), y1: f(y1, k.1, h, true) }
            }
            None => IRect::wh(w as i32, h as i32),
        };
        // kept on whole pixels: the corner here, the edges below
        let on = (self.output && snapping == shrink::ALWAYS).then(|| shrink::on_pixels(&m, w as f64, h as f64)).flatten();
        let m = &on.map_or(m, |(x0, y0, ..)| Mat { tx: x0, ty: y0, ..m });
        let keep;
        let px = if px.as_ptr() == t.px.as_ptr() {
            keep = px.to_vec();
            &keep[..]
        } else {
            px
        };
        let bits = Bits { px, w, h };
        let int = |v: f64| (v - v.round()).abs() < 1e-6;
        if m.a == 1.0 && m.d == 1.0 && m.b == 0.0 && m.c == 0.0 && int(m.tx) && int(m.ty) {
            let t0 = stats::start();
            blit_part(&bits, part, m.tx.round() as i32, m.ty.round() as i32, cx, t, B_NORMAL);
            stats::add(1, t0);
            return;
        }
        let t0 = stats::start();
        let mut mipped = Vec::new();
        let inv = m.invert();
        let paint = if self.shrinks(k, &inv) && (k != (1.0, 1.0) || !smoothing) {
            Paint::Shrunk { bits, inv, repeat: false, cx: *cx }
        } else {
            let (bits, inv) = paint::mip(bits, inv, smoothing, &mut mipped);
            Paint::Bitmap { bits, inv, repeat: false, smooth: smoothing, lanczos: self.lanczos(smoothing, &inv), cx: *cx }
        };
        self.path.clear();
        let (x0, y0, mut x1, mut y1) = (part.x0 as f64, part.y0 as f64, part.x1 as f64, part.y1 as f64);
        if let Some((l, u, r, b)) = on {
            if part.x1 == w as i32 {
                x1 = (r - l) / m.a;
            }
            if part.y1 == h as i32 {
                y1 = (b - u) / m.d;
            }
        }
        let a = tp(m, x0, y0);
        self.path.move_to(a.0, a.1);
        for (x, y) in [(x1, y0), (x1, y1), (x0, y1)] {
            let q = tp(m, x, y);
            self.path.line_to(q.0, q.1);
        }
        self.path.close();
        self.fill_lines(false, Rule::NonZero, &paint, t, B_NORMAL);
        stats::add(2, t0);
    }

    fn draw_static_text(&mut self, id: u16, m: &Mat, cx: &Cx, t: &mut Target) {
        let Some(Char::Text(text)) = lib().get(id) else { return };
        let tm = textfit::placed(m).mul(&Mat::from_swf(&text.matrix));
        let (mut font, mut color, mut height) = (0u16, 0xFF00_0000u32, 0.0f64);
        let (mut x, mut y) = (0.0f64, 0.0f64);
        for rec in &text.records {
            if let Some(f) = rec.font_id {
                font = f;
            }
            if let Some(c) = &rec.color {
                color = ((c.a as u32) << 24) | ((c.r as u32) << 16) | ((c.g as u32) << 8) | c.b as u32;
            }
            if let Some(v) = rec.x_offset {
                x = v.to_pixels();
            }
            if let Some(v) = rec.y_offset {
                y = v.to_pixels();
            }
            if let Some(h) = rec.height {
                height = h.get() as f64;
            }
            let Some(fm) = font_metrics(font) else { continue };
            let k = height / fm.em;
            for ge in &rec.glyphs {
                if let Some(g) = shape::glyph_of(font, ge.index) {
                    let gm = textfit::glyph(&tm, k, x, y, k * fm.em / 20.0 * fm.x_height);
                    self.draw_geom(&GeomRef::Lib(g), &gm, cx, Some(color), t, B_NORMAL);
                }
                x += ge.advance as f64 / 20.0;
            }
        }
    }

    fn draw_text_field(&mut self, td: &crate::flash::text::TextData, m: &Mat, cx: &Cx, t: &mut Target) {
        let m = &textfit::placed(m);
        let r = (td.x0, td.y0, td.w, td.h);
        if td.background {
            self.fill_rect(r, None, 0xFF00_0000 | td.background_color, m, cx, t);
        }
        if td.border {
            self.fill_rect(r, Some((r.0 + 1.0, r.1 + 1.0, r.2 - 2.0, r.3 - 2.0)), 0xFF00_0000 | td.border_color, m, cx, t);
        }
        let b = m.transform_rect(&Rect::xywh(r.0, r.1, r.2, r.3));
        let saved = t.clip;
        t.clip = t.clip.intersect(&IRect::cover(b.x0, b.y0, b.x1, b.y1));
        if !t.clip.is_empty() {
            for g in td.glyphs() {
                if let Some(geom) = shape::glyph_of(g.font, g.index) {
                    let small = font_metrics(g.font).map_or(0.0, |f| g.scale * f.em / 20.0 * f.x_height);
                    let gm = textfit::glyph(m, g.scale, g.x, g.y, small);
                    self.draw_geom(&GeomRef::Lib(geom), &gm, cx, Some(g.color), t, B_NORMAL);
                }
            }
        }
        t.clip = saved;
    }

    // -------------------------------------------------------------- display objects

    /// Draw an object. For `Mode::Root`, `pm` and `pcx` are the object's full
    /// transform; otherwise they are its parent's.
    pub fn render_object(&mut self, o: *mut Obj, pm: &Mat, pcx: &CxForm, t: &mut Target, mode: Mode) {
        if stats::on() {
            stats::add(14, Some(crate::clock::ticks()));
        }
        let ob = unsafe { &*o };
        let d = disp(ob);
        let (mut m, cx) = match mode {
            Mode::Root => (*pm, *pcx),
            Mode::Normal => {
                if !d.visible || d.is_mask {
                    self.passing(t);
                    return;
                }
                (pm.mul(&interp::matrix(d, self.interp)), pcx.mul(&interp::cxform(d, self.interp)))
            }
        };
        if !self.mask_mode && cx.mul[3] <= 0.0 && cx.add[3] <= 0.0 && d.filters.is_empty() {
            self.passing(t);
            return;
        }
        let saved = t.clip;
        if let Some((sx, sy, sw, sh)) = interp::scroll_rect(d, self.interp) {
            let r = m.transform_rect(&Rect::xywh(0.0, 0.0, sw, sh));
            t.clip = t.clip.intersect(&IRect::cover(r.x0.round(), r.y0.round(), r.x1.round(), r.y1.round()));
            m = m.mul(&Mat { tx: -sx, ty: -sy, ..Mat::IDENTITY });
        }
        if !t.clip.is_empty() {
            let normal = mode == Mode::Normal && !self.mask_mode;
            let filters: Vec<Filter> = if normal {
                d.filters.iter().filter_map(|f| filters::from_val(*f)).map(|f| f.scaled(self.scale, self.scale)).collect()
            } else {
                Vec::new()
            };
            let blend_mode = if normal { d.blend } else { B_NORMAL };
            let has_mask = normal && !d.mask.is_null();
            // (the still-part cache decides the same way)
            if normal && still::layered(d, &cx, !filters.is_empty()) {
                self.render_layered(o, &m, &cx, &filters, blend_mode, has_mask, t);
            } else {
                self.render_content(o, &m, &cx, t);
            }
        } else {
            self.passing(t);
        }
        t.clip = saved;
    }

    /// The object's own drawing and its children, straight into `t`.
    fn render_content(&mut self, o: *mut Obj, m: &Mat, cx: &CxForm, t: &mut Target) {
        let ob = unsafe { &*o };
        let d = disp(ob);
        let depth = self.band.stack.len();
        // starting from a saved frame inside this object: its own drawing
        // and the children before the point are in it
        let on_resume = !self.band.resumed && inside(&self.band.stack, &self.band.resume);
        if !on_resume {
            self.render_own(o, m, cx, t);
        }
        let children = d.children.clone();
        let mut i = 0;
        while i < children.len() {
            if on_resume && !self.band.resumed {
                let ri = self.band.resume[depth] as usize;
                if i < ri {
                    i += 1;
                    continue;
                }
                if i == ri && self.band.resume.len() == depth + 1 {
                    self.band.resumed = true;
                }
            }
            if !self.band.captured && self.band.capture.len() == depth + 1 && self.band.capture[depth] as usize == i && self.band.capture.starts_with(&self.band.stack) {
                self.save(t);
            }
            let ch = children[i];
            let cd = disp(unsafe { &*ch });
            self.band.stack.push(i as u32);
            if cd.clip_depth > 0 {
                let mut j = i + 1;
                while j < children.len() && disp(unsafe { &*children[j] }).depth <= cd.clip_depth as i32 {
                    j += 1;
                }
                self.render_clipped(ch, &children[i + 1..j], m, cx, t);
                self.band.stack.pop();
                // past the point (or the object holding it)
                if on_resume {
                    self.band.resumed = true;
                }
                i = j;
                continue;
            }
            self.render_object(ch, m, cx, t, Mode::Normal);
            self.band.stack.pop();
            if on_resume {
                self.band.resumed = true;
            }
            i += 1;
        }
        // the point after the last child
        if on_resume {
            self.band.resumed = true;
        }
        let n = children.len();
        if !self.band.captured && self.band.capture.len() == depth + 1 && self.band.capture[depth] as usize == n && self.band.capture.starts_with(&self.band.stack) {
            self.save(t);
        }
    }

    /// The object's own drawing (not its children).
    fn render_own(&mut self, o: *mut Obj, m: &Mat, cx: &CxForm, t: &mut Target) {
        self.render_own_parts(o, m, cx, t, true);
    }

    /// The object's own drawing; a Bitmap's pixels only with `bitmaps`.
    fn render_own_parts(&mut self, o: *mut Obj, m: &Mat, cx: &CxForm, t: &mut Target, bitmaps: bool) {
        let ob = unsafe { &*o };
        let d = disp(ob);
        let c = Cx::from(cx);
        if !d.opaque_bg.is_nullish() {
            let col = crate::conv::to_uint32(d.opaque_bg).unwrap_or(0);
            let b = local_bounds(ob);
            if !b.is_empty_bounds() {
                self.fill_rect((b.x0, b.y0, b.w(), b.h()), None, 0xFF00_0000 | col, m, &c, t);
            }
        }
        match &mut d.kind {
            DKind::Shape => {
                if let Some(g) = d.symbol.and_then(shape::shape) {
                    self.draw_geom(&GeomRef::Lib(g), m, &c, None, t, B_NORMAL);
                }
            }
            DKind::Morph => {
                if let Some(g) = d.symbol.and_then(|id| shape::morph_at(id, d.ratio)) {
                    self.draw_geom(&GeomRef::Lib(g), m, &c, None, t, B_NORMAL);
                }
            }
            DKind::StaticText => {
                if let Some(id) = d.symbol {
                    self.draw_static_text(id, m, &c, t);
                }
            }
            DKind::Bitmap { data, smoothing, snapping } => {
                if bitmaps {
                    let (data, smoothing, snapping) = (*data, *smoothing, *snapping);
                    self.draw_bitmap(data, smoothing, snapping, m, &c, t);
                }
            }
            DKind::Text(td) => {
                let td: *const crate::flash::text::TextData = &**td;
                self.draw_text_field(unsafe { &*td }, m, &c, t);
            }
            _ => {}
        }
        if !d.graphics.is_nullish() {
            if let Some(g) = d.graphics.as_obj().and_then(|g| g.native::<crate::flash::graphics::GraphicsData>()) {
                if !g.cmds.is_empty() {
                    match &g.geom {
                        Some((v, geom)) if *v == g.version => {
                            let geom = geom.clone();
                            self.draw_geom(&GeomRef::Own(geom), m, &c, None, t, B_NORMAL);
                        }
                        _ => {
                            let geom = std::sync::Arc::new(shape::from_commands(&g.cmds));
                            self.draw_geom(&GeomRef::Own(geom), m, &c, None, t, B_NORMAL);
                        }
                    }
                }
            }
        }
    }

    /// Render a mask object into a coverage buffer covering `r`.
    fn mask_buffer(&mut self, mask: *mut Obj, full: &Mat, r: IRect, origin: (i32, i32)) -> Vec<u32> {
        let (w, h) = (r.w(), r.h());
        let mut buf = vec![0u32; (w * h) as usize];
        let mut mt = Target::part(&mut buf, r, origin);
        let mm = Mat { tx: full.tx - origin.0 as f64, ty: full.ty - origin.1 as f64, ..*full };
        let was = self.mask_mode;
        self.mask_mode = true;
        self.band.stack.push(u32::MAX);
        self.render_object(mask, &mm, &CxForm::IDENTITY, &mut mt, Mode::Root);
        self.band.stack.pop();
        self.mask_mode = was;
        buf
    }

    /// The steps `draw` gathers, instead of drawing them, in a layer holding
    /// `r` (see Target::part).
    fn gather_part(&mut self, r: IRect, origin: (i32, i32), draw: impl FnOnce(&mut Renderer, &mut Target)) -> Vec<Step> {
        let before = std::mem::take(&mut self.collect.as_mut().unwrap().steps);
        draw(self, &mut Target::part(&mut [], r, origin));
        std::mem::replace(&mut self.collect.as_mut().unwrap().steps, before)
    }

    /// mask_buffer, gathered.
    fn gather_mask(&mut self, mask: *mut Obj, full: &Mat, r: IRect, origin: (i32, i32)) -> Vec<Step> {
        let mm = Mat { tx: full.tx - origin.0 as f64, ty: full.ty - origin.1 as f64, ..*full };
        let was = std::mem::replace(&mut self.mask_mode, true);
        let steps = self.gather_part(r, origin, |s, t| s.render_object(mask, &mm, &CxForm::IDENTITY, t, Mode::Root));
        self.mask_mode = was;
        steps
    }

    /// Children `items` masked by the timeline mask layer `mask`.
    fn render_clipped(&mut self, mask: *mut Obj, items: &[*mut Obj], m: &Mat, cx: &CxForm, t: &mut Target) {
        if items.is_empty() {
            return;
        }
        let md = disp(unsafe { &*mask });
        let mm = m.mul(&interp::matrix(md, self.interp));
        let b = mm.transform_rect(&local_bounds(unsafe { &*mask }));
        let area = IRect::cover(b.x0, b.y0, b.x1, b.y1);
        let r = area.intersect(&t.clip);
        if r.is_empty() {
            return;
        }
        let origin = (area.x0, area.y0);
        if self.collect.is_some() {
            let mask = Some(self.gather_mask(mask, &mm, r, origin));
            let lm = Mat { tx: m.tx - origin.0 as f64, ty: m.ty - origin.1 as f64, ..*m };
            let steps = self.gather_part(r, origin, |s, t| items.iter().for_each(|&it| s.render_object(it, &lm, cx, t, Mode::Normal)));
            let l = LayerStep { steps, mask, area, margins: (0, 0, 0, 0), filters: Vec::new(), cx: Cx::IDENTITY, mode: B_NORMAL, clip: t.clip };
            self.collect.as_mut().unwrap().steps.push(Step::Layer(Box::new(l)));
            return;
        }
        let t0 = stats::start();
        let mbuf = self.mask_buffer(mask, &mm, r, origin);
        stats::add(7, t0);
        let (w, h) = (r.w(), r.h());
        let mut buf = vec![0u32; (w * h) as usize];
        {
            let mut lt = Target::part(&mut buf, r, origin);
            let lm = Mat { tx: m.tx - origin.0 as f64, ty: m.ty - origin.1 as f64, ..*m };
            self.band.stack.push(u32::MAX);
            for &it in items {
                self.render_object(it, &lm, cx, &mut lt, Mode::Normal);
            }
            self.band.stack.pop();
        }
        apply_mask(&mut buf, &mbuf);
        composite(&buf, r, &Cx::IDENTITY, B_NORMAL, t);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_layered(&mut self, o: *mut Obj, m: &Mat, cx: &CxForm, filters: &[Filter], mode: u8, has_mask: bool, t: &mut Target) {
        let ob = unsafe { &*o };
        let d = disp(ob);
        if let Some(c) = self.collect.as_mut().filter(|_| d.scroll_rect.is_some()) {
            // (such a layer's corner depends on the clip)
            c.failed = true;
            return;
        }
        let (mut ml, mut mt, mut mr, mut mb) = (0.0, 0.0, 0.0, 0.0);
        for f in filters {
            let (l, tp_, r, b) = f.margins();
            ml += l;
            mt += tp_;
            mr += r;
            mb += b;
        }
        let (ml, mt, mr, mb) = (ml.ceil() as i32, mt.ceil() as i32, mr.ceil() as i32, mb.ceil() as i32);
        let dev = if d.scroll_rect.is_some() {
            t.clip
        } else {
            let b = reach_bounds(o, m, self.scale, self.interp, 0);
            IRect::cover(b.x0, b.y0, b.x1, b.y1)
        };
        if dev.is_empty() {
            return;
        }
        let area = IRect { x0: dev.x0 - ml, y0: dev.y0 - mt, x1: dev.x1 + mr, y1: dev.y1 + mb };
        let margins = (ml, mt, mr, mb);
        let r = layer_part(&area, margins, &t.clip);
        if no_layer(&r) {
            return;
        }
        let (w, h) = (r.w(), r.h());
        let origin = (area.x0, area.y0);
        if self.collect.is_some() {
            let lm = Mat { tx: m.tx - origin.0 as f64, ty: m.ty - origin.1 as f64, ..*m };
            let steps = self.gather_part(r, origin, |s, t| s.render_content(o, &lm, &CxForm::IDENTITY, t));
            let mask = has_mask.then(|| {
                let full = self.stage_to_target.mul(&interp::concat_matrix(unsafe { &*d.mask }, self.interp));
                self.gather_mask(d.mask, &full, r, origin)
            });
            let l = LayerStep { steps, mask, area, margins, filters: filters.to_vec(), cx: Cx::from(cx), mode, clip: t.clip };
            self.collect.as_mut().unwrap().steps.push(Step::Layer(Box::new(l)));
            return;
        }
        let mut buf = vec![0u32; (w * h) as usize];
        {
            let mut lt = Target::part(&mut buf, r, origin);
            let lm = Mat { tx: m.tx - origin.0 as f64, ty: m.ty - origin.1 as f64, ..*m };
            self.band.stack.push(u32::MAX);
            self.render_content(o, &lm, &CxForm::IDENTITY, &mut lt);
            self.band.stack.pop();
        }
        let t0 = stats::start();
        fcache::apply(filters, &mut buf, w as usize, h as usize);
        stats::add(5, t0);
        if has_mask {
            let t0 = stats::start();
            let full = self.stage_to_target.mul(&interp::concat_matrix(unsafe { &*d.mask }, self.interp));
            let mbuf = self.mask_buffer(d.mask, &full, r, origin);
            apply_mask(&mut buf, &mbuf);
            stats::add(7, t0);
        }
        let t0 = stats::start();
        composite(&buf, r, &Cx::from(cx), mode, t);
        stats::add(6, t0);
    }
}

/// An object's own drawing (what the renderer would draw of it into `r`)
/// recorded as paths for the GPU to fill.
pub fn record_own(o: *mut Obj, m: &Mat, scale: f64, mask: bool, r: IRect) -> Vec<VPath> {
    let mut none: [u32; 0] = [];
    let mut t = Target::part(&mut none, r, (0, 0));
    let mut rd = Renderer::new(Mat::IDENTITY, scale);
    rd.hires = true;
    rd.mask_mode = mask;
    rd.record = Some(Vec::new());
    rd.render_own_parts(o, m, &CxForm::IDENTITY, &mut t, false);
    rd.record.take().unwrap_or_default()
}

/// Where drawing `o` with `m` can reach: its bounds, with the filters of
/// the objects inside it grown by their margins (`scale` as the renderer
/// scales filters). Flash's bounds leave filters out, but a layer must hold
/// everything drawn into it: a glow inside a clip drawn with a blend mode
/// was cut off at the clip's bounds (the glow over a field just beaten).
pub fn reach_bounds(o: *mut Obj, m: &Mat, scale: f64, interp: bool, depth: u32) -> Rect {
    let ob = unsafe { &*o };
    let d = disp(ob);
    if d.scroll_rect.is_some() || depth > 64 {
        return m.transform_rect(&local_bounds(ob));
    }
    let mut r = m.transform_rect(&self_bounds(ob));
    for &c in &d.children {
        let cd = disp(unsafe { &*c });
        // timeline mask layers do not count
        if cd.clip_depth > 0 {
            continue;
        }
        let mut cr = reach_bounds(c, &m.mul(&interp::matrix(cd, interp)), scale, interp, depth + 1);
        if !cr.is_empty_bounds() {
            for f in cd.filters.iter().filter_map(|f| filters::from_val(*f)) {
                let (l, t, rr, b) = f.scaled(scale, scale).margins();
                cr = Rect { x0: cr.x0 - l, y0: cr.y0 - t, x1: cr.x1 + rr, y1: cr.y1 + b };
            }
        }
        r.union(&cr);
    }
    r
}

/// `Renderer::lanczos` without the resolution check.
fn use_lanczos(smooth: bool, inv: &Mat) -> bool {
    let k = lanczos::MIN_SCALE;
    !smooth && lanczos::enabled() && (inv.a * inv.d - inv.b * inv.c).abs() * k * k < 1.0
}

/// Pixels of a fill's bitmap, and how many of them span one logical pixel
/// (more than one for a high-resolution copy, used when `hires`).
type Pixels = (&'static [u32], u32, u32, (f64, f64));

fn bitmap_pixels(src: &BmpRef, hires: bool) -> Option<Pixels> {
    match src {
        BmpRef::Symbol(id) => {
            let b = symbol_bits(*id)?;
            Some((&b.2[..], b.0, b.1, (1.0, 1.0)))
        }
        BmpRef::Data(v) => {
            let b = unsafe { &*bmp_ptr(*v)? };
            if let (Some(hi), true) = (&b.hi, hires) {
                let px: &'static [u32] = unsafe { &*(&hi.px[..] as *const [u32]) };
                return Some((px, hi.w, hi.h, (hi.sx, hi.sy)));
            }
            let px: &'static [u32] = unsafe { &*(b.px_ref() as *const [u32]) };
            if px.len() < (b.w * b.h) as usize {
                return None;
            }
            Some((px, b.w, b.h, (1.0, 1.0)))
        }
    }
}

/// A scale within half a pixel of 1 across the whole bitmap becomes 1, so a
/// high-resolution copy shown at its own size is copied, not resampled.
fn snap(mut m: Mat, w: u32, h: u32) -> Mat {
    if m.b == 0.0 && m.c == 0.0 && (m.a - 1.0).abs() * (w as f64) < 0.5 && (m.d - 1.0).abs() * (h as f64) < 0.5 {
        m.a = 1.0;
        m.d = 1.0;
        let near = |v: f64| if (v - v.round()).abs() < 1e-3 { v.round() } else { v };
        m.tx = near(m.tx);
        m.ty = near(m.ty);
    }
    m
}

/// Multiply a layer by a mask's alpha.
fn apply_mask(buf: &mut [u32], mask: &[u32]) {
    for (p, m) in buf.iter_mut().zip(mask) {
        let a = m >> 24;
        *p = if a == 0 { 0 } else { scale(*p, a + (a >> 7)) };
    }
}

/// Composite a layer placed at `r` onto the target.
fn composite(buf: &[u32], r: IRect, cx: &Cx, mode: u8, t: &mut Target) {
    let c = r.intersect(&t.clip);
    if c.is_empty() {
        return;
    }
    let ident = cx.is_identity();
    let xf = cx.prepare();
    let lw = r.w() as usize;
    let row = |y: i32, dst: &mut [u32]| {
        let src = &buf[(y - r.y0) as usize * lw + (c.x0 - r.x0) as usize..][..c.w() as usize];
        if ident {
            paint::blend_row(mode, dst, src);
            return;
        }
        for (d, &s) in dst.iter_mut().zip(src) {
            let s = xf.apply(s);
            if s == 0 && mode <= B_LAYER {
                continue;
            }
            *d = if mode <= B_LAYER { over(*d, s) } else { blend(mode, *d, s) };
        }
    };
    for_rows(c, t, &row);
}

/// Run `row` over the rows of `c` (inside `t`), on the render pool when
/// there are many pixels. Each row is handled once, by one thread.
fn for_rows(c: IRect, t: &mut Target, row: &(dyn Fn(i32, &mut [u32]) + Sync)) {
    if (c.w() as i64) * (c.h() as i64) >= BIG_DRAW && !work::in_task() {
        let (w, x0, y0) = (c.w() as usize, c.x0, c.y0);
        let out = pool::SharedMut(t.px.as_mut_ptr());
        let (tw, tox, toy) = (t.w, t.ox, t.oy);
        pool::par_for(c.h() as usize, (32768 / w).max(1), &|range| {
            for r in range {
                let y = y0 + r as i32;
                let i = ((y - toy) * tw + (x0 - tox)) as usize;
                // rows are disjoint
                row(y, unsafe { out.slice(i, w) });
            }
        });
        return;
    }
    for y in c.y0..c.y1 {
        let i = t.idx(c.x0, y);
        row(y, &mut t.px[i..][..c.w() as usize]);
    }
}

/// Copy a bitmap at an integer offset, through a color transform.
fn blit(b: &Bits, dx: i32, dy: i32, cx: &Cx, t: &mut Target, mode: u8) {
    blit_part(b, IRect::wh(b.w as i32, b.h as i32), dx, dy, cx, t, mode);
}

/// Copy the `part` of a bitmap (in its pixels) placed with its origin at
/// (dx, dy), through a color transform.
fn blit_part(b: &Bits, part: IRect, dx: i32, dy: i32, cx: &Cx, t: &mut Target, mode: u8) {
    let r = IRect { x0: dx + part.x0, y0: dy + part.y0, x1: dx + part.x1, y1: dy + part.y1 };
    let c = r.intersect(&t.clip);
    if c.is_empty() {
        return;
    }
    let ident = cx.is_identity();
    let xf = cx.prepare();
    let row = |y: i32, dst: &mut [u32]| {
        let src = &b.px[((y - dy) as u32 * b.w) as usize + (c.x0 - dx) as usize..][..c.w() as usize];
        if ident && mode == B_NORMAL {
            paint::over_row(dst, src);
            return;
        }
        if ident {
            paint::blend_row(mode, dst, src);
            return;
        }
        for (d, &s) in dst.iter_mut().zip(src) {
            let s = xf.apply(s);
            *d = if mode == B_NORMAL { over(*d, s) } else { blend(mode, *d, s) };
        }
    };
    for_rows(c, t, &row);
}

// ------------------------------------------------------------------ entry points

// ------------------------------------------------------------------ preparation

/// Do everything that changes shared state before drawing: decode bitmaps,
/// lay out text, build Graphics geometry. Drawing itself then only reads the
/// display tree, so bands of a frame can be drawn on several threads.
pub fn prepare(o: *mut Obj) {
    prepare_(o, true);
}

/// As prepare, for the GPU renderer, which does not use the content
/// rectangles of bitmaps (finding them reads every pixel that changed).
pub fn prepare_gpu(o: *mut Obj) {
    prepare_(o, false);
}

fn prepare_(o: *mut Obj, content: bool) {
    static FONTS: std::sync::Once = std::sync::Once::new();
    FONTS.call_once(crate::flash::text::preload_fonts);
    prepare_tree(o, 0, content);
}

fn prepare_bitmap(v: Val) {
    if let Some(b) = bmp_ptr_lazy(v) {
        unsafe { (*b).decode() };
    }
}

/// Bitmaps at least this large are drawn only where they hold pixels.
const CONTENT_MIN: u32 = 1 << 16;

/// Find the part of a large transparent bitmap that holds non-transparent
/// pixels. The game's battlefield is a stack of field-sized bitmaps, most
/// of them nearly empty; each was resampled in full at every frame.
fn find_content(v: Val) {
    let Some(b) = bmp_ptr(v) else { return };
    let b = unsafe { &mut *b };
    if b.content_ver == b.version {
        return;
    }
    b.content = None;
    if !b.transparent || b.w * b.h < CONTENT_MIN || b.px_ref().len() < (b.w * b.h) as usize {
        return;
    }
    b.content = Some(content_rect(b.px_ref(), b.w as usize, b.h as usize));
    b.content_ver = b.version;
}

/// The smallest (x0, y0, x1, y1) holding every non-zero pixel; an empty
/// rectangle when there are none.
fn content_rect(px: &[u32], w: usize, h: usize) -> [i32; 4] {
    let row = |y: usize| &px[y * w..][..w];
    let Some(y0) = (0..h).find(|&y| row(y).iter().any(|&p| p != 0)) else { return [0, 0, 0, 0] };
    let y1 = (y0..h).rev().find(|&y| row(y).iter().any(|&p| p != 0)).unwrap_or(y0) + 1;
    let (mut x0, mut x1) = (w, 0);
    for y in y0..y1 {
        let r = row(y);
        if let Some(a) = r[..x0].iter().position(|&p| p != 0) {
            x0 = a;
        }
        if let Some(b) = r[x1..].iter().rposition(|&p| p != 0) {
            x1 = x1 + b + 1;
        }
        if x0 == 0 && x1 == w {
            break;
        }
    }
    [x0 as i32, y0 as i32, x1.max(x0) as i32, y1 as i32]
}

fn prepare_tree(o: *mut Obj, depth: u32, content: bool) {
    if o.is_null() || depth > 256 {
        return;
    }
    let ob = unsafe { &mut *o };
    let Some(d) = try_disp(Val::obj(ob)) else { return };
    match &mut d.kind {
        DKind::Bitmap { data, .. } => {
            prepare_bitmap(*data);
            if content {
                find_content(*data);
            }
        }
        DKind::Text(td) => td.layout(),
        _ => {}
    }
    if let Some(g) = d.graphics.as_obj().and_then(|g| g.native_mut::<crate::flash::graphics::GraphicsData>()) {
        if !g.cmds.is_empty() && g.geom.as_ref().is_none_or(|(v, _)| *v != g.version) {
            let geom = shape::from_commands(&g.cmds);
            for it in &geom.items {
                let f = match it {
                    Item::Fill { spec, .. } => spec,
                    Item::Stroke { spec, .. } => &spec.fill,
                };
                if let FillSpec::Bitmap { src: BmpRef::Data(v), .. } = f {
                    prepare_bitmap(*v);
                }
            }
            g.geom = Some((g.version, std::sync::Arc::new(geom)));
        } else if let Some((_, geom)) = &g.geom {
            // the bitmaps a fill uses may have been replaced or redrawn
            for it in &geom.items {
                if let Item::Fill { spec: FillSpec::Bitmap { src: BmpRef::Data(v), .. }, .. } = it {
                    prepare_bitmap(*v);
                }
            }
        }
    }
    if !d.mask.is_null() {
        prepare_tree(d.mask, depth + 1, content);
    }
    for i in 0..d.children.len() {
        // children do not change while preparing (no game code runs)
        let c = d.children[i];
        prepare_tree(c, depth + 1, content);
    }
}

/// Does drawing `v` (a display object or BitmapData) gain from a higher
/// resolution: does it hold vector shapes, text, or bitmaps that have
/// high-resolution copies of their own?
pub fn gains_resolution(v: Val) -> bool {
    if let Some(b) = bmp_ptr_lazy(v) {
        return unsafe { (*b).hi.is_some() };
    }
    match v.as_obj() {
        Some(o) => tree_gains(o, 0),
        None => false,
    }
}

fn tree_gains(o: *mut Obj, depth: u32) -> bool {
    if o.is_null() || depth > 256 {
        return false;
    }
    let Some(d) = try_disp(Val::obj(unsafe { &mut *o })) else { return false };
    let own = match &d.kind {
        DKind::Shape | DKind::Morph | DKind::StaticText | DKind::Text(_) => true,
        DKind::Bitmap { data, .. } => gains_resolution(*data),
        _ => false,
    };
    let graphics = d
        .graphics
        .as_obj()
        .and_then(|g| g.native::<crate::flash::graphics::GraphicsData>())
        .is_some_and(|g| !g.cmds.is_empty());
    own || graphics || d.children.iter().any(|&c| disp(unsafe { &*c }).visible && tree_gains(c, depth + 1))
}

/// Raw pointers handed to band threads; the display tree is not touched by
/// anything else while they run.
struct Shared(*mut Obj);
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    fn get(&self) -> *mut Obj {
        self.0
    }
}

/// Draw `clip` of a surface in bands of rows on the render pool. `px` holds
/// rows `w` wide whose first pixel is at `origin`. `draw` gets a fresh
/// renderer per thread and a target holding one band; results are the same
/// for any number of threads.
#[allow(clippy::too_many_arguments)]
fn in_bands(
    px: &mut [u32],
    w: i32,
    origin: (i32, i32),
    clip: IRect,
    threads: usize,
    make: &(dyn Fn() -> Renderer + Sync),
    draw: &(dyn Fn(&mut Renderer, &mut Target) + Sync),
) {
    if clip.is_empty() {
        return;
    }
    let h = clip.h();
    // more bands than threads balances uneven content
    let bands = (threads * 2).min(h.max(1) as usize).max(1);
    let rows = (h as usize).div_ceil(bands);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let (ox, oy) = origin;
    let body = &mut px[((clip.y0 - oy) * w) as usize..((clip.y1 - oy) * w) as usize];
    let chunks: Vec<std::sync::Mutex<(i32, &mut [u32])>> =
        body.chunks_mut(rows * w as usize).enumerate().map(|(i, c)| std::sync::Mutex::new((clip.y0 + (i * rows) as i32, c))).collect();
    let work = || {
        let mut r = make();
        loop {
            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(c) = chunks.get(i) else { break };
            let mut g = c.lock().unwrap();
            let (y0, ref mut px) = *g;
            let y1 = y0 + (px.len() / w as usize) as i32;
            let mut t = Target { px, w, ox, oy: y0, clip: IRect { x0: ox, y0, x1: ox + w, y1 } };
            t.clip = t.clip.intersect(&clip);
            draw(&mut r, &mut t);
        }
    };
    if threads <= 1 {
        work();
    } else {
        pool::with_threads(threads).run(&work);
    }
}

/// Draw the stage scaled by (kx, ky) into a new w x h frame.
pub fn render_stage_with(k: (f64, f64), w: i32, h: i32, threads: usize) -> Vec<u32> {
    if !still::enabled() {
        return render_stage_inner(k, w, h, threads, false);
    }
    let buf = render_stage_inner(k, w, h, threads, true);
    if still::verify() {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let full = render_stage_inner(k, w, h, threads, false);
        let diff = full.iter().zip(&buf).filter(|(a, b)| a != b).count();
        if diff > 0 {
            let i = full.iter().zip(&buf).position(|(a, b)| a != b).unwrap();
            eprintln!("[still] frame {n}: {diff} pixels differ from a full drawing, first at ({}, {}): {:08x} vs {:08x}", i as i32 % w, i as i32 / w, buf[i], full[i]);
        }
    }
    buf
}

/// What a frame band does with the still-part cache.
struct BandPlan {
    resume: Option<(Vec<u32>, pool::SharedMut<u32>)>,
    capture: Option<(Vec<u32>, pool::SharedMut<u32>)>,
    failed: std::sync::atomic::AtomicBool,
}

fn render_stage_inner(k: (f64, f64), w: i32, h: i32, threads: usize, use_still: bool) -> Vec<u32> {
    let p = player();
    prepare(p.stage);
    let bg = 0xFF00_0000 | (p.background & 0xFF_FFFF);
    let m = Mat { a: k.0, b: 0.0, c: 0.0, d: k.1, tx: 0.0, ty: 0.0 };
    let stage = Shared(p.stage);
    // GCCS_RENDER_LOGICAL=1 ignores high-resolution copies (for checks)
    static LOGICAL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let hires = !*LOGICAL.get_or_init(|| std::env::var_os("GCCS_RENDER_LOGICAL").is_some());
    let interp = interp::on();
    let scale = k.0.min(k.1);
    let n = (w * h) as usize;
    let mut plan = use_still.then(|| {
        let seed = still::H::of(&[w as u64, h as u64, k.0.to_bits(), k.1.to_bits(), hires as u64, interp as u64, bg as u64, crate::settings::looks() as u64]);
        still::plan(p.stage, &m, interp, seed, n)
    });
    // a frame started from a snapshot gets its rows copied in by each band
    let resuming = plan.as_ref().is_some_and(|p| p.resume.is_some());
    let mut buf = if resuming { vec![0u32; n] } else { vec![bg; n] };
    let band_plan = BandPlan {
        resume: plan.as_ref().and_then(|p| p.resume.as_ref()).map(|s| (s.path.clone(), pool::SharedMut(s.px.as_ptr() as *mut u32))),
        capture: plan.as_mut().and_then(|p| {
            let px = p.capture_px.as_mut_ptr();
            p.capture.as_ref().map(|(path, _)| (path.clone(), pool::SharedMut(px)))
        }),
        failed: std::sync::atomic::AtomicBool::new(false),
    };
    let make = || {
        let mut r = Renderer::new(m, scale);
        r.hires = hires;
        r.output = true;
        r.interp = interp;
        r
    };
    let bp = &band_plan;
    in_bands(&mut buf, w, (0, 0), IRect::wh(w, h), threads, &make, &|r, t| {
        let setup = |r: &mut Renderer, resume: bool| {
            r.band = Band::default();
            if let (Some((path, _)), true) = (&bp.resume, resume) {
                r.band.resume = path.clone();
                r.band.resumed = false;
            }
            if let Some((path, px)) = &bp.capture {
                r.band.capture = path.clone();
                r.band.captured = false;
                r.band.sink = px.0;
                r.band.sink_w = w;
            }
        };
        setup(r, true);
        if let Some((_, px)) = &bp.resume {
            // rows of the snapshot are only read
            let src = unsafe { std::slice::from_raw_parts(px.0.add((t.oy * w) as usize), t.px.len()) };
            t.px.copy_from_slice(src);
        }
        r.render_object(stage.get(), &m, &CxForm::IDENTITY, t, Mode::Root);
        if !r.band.resumed {
            // the point was never reached: draw the band in full
            t.px.fill(bg);
            setup(r, false);
            r.render_object(stage.get(), &m, &CxForm::IDENTITY, t, Mode::Root);
        }
        if !r.band.captured {
            bp.failed.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        r.band = Band::default();
    });
    if let Some(p) = plan {
        still::finish(p, !band_plan.failed.load(std::sync::atomic::Ordering::Relaxed));
    }
    buf
}

/// Threads for drawing frames: GCCS_RENDER_THREADS, else the CPU count (max 16).
pub fn render_threads() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("GCCS_RENDER_THREADS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(16))
            .max(1)
    })
}

// ------------------------------------------------------------------ output

/// How the stage reaches the screen.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ScaleMode {
    /// vectors, text and the bitmaps the game draws into are rendered at the
    /// output resolution (the default)
    Native,
    /// Flash's own pixels: the stage is drawn at its logical size, then
    /// enlarged with nearest-neighbour sampling
    Exact,
}

struct Output {
    mode: ScaleMode,
    scale: f64,
    /// the largest scale the output can reach (the window made
    /// fullscreen on the largest screen); 0 when unknown
    largest: f64,
}

static OUTPUT: std::sync::Mutex<Output> = std::sync::Mutex::new(Output { mode: ScaleMode::Native, scale: 1.0, largest: 0.0 });

/// Set the scale mode and the expected stage-to-output scale. The scale
/// decides the resolution of new high-resolution bitmap copies.
pub fn set_output(mode: ScaleMode, scale: f64) {
    let mut o = OUTPUT.lock().unwrap();
    (o.mode, o.scale) = (mode, scale);
}

/// The largest scale the output can reach. Copies are made for it, since
/// one made for a smaller window stays coarse when the window grows.
pub fn set_largest_scale(scale: f64) {
    OUTPUT.lock().unwrap().largest = scale;
}

pub fn scale_mode() -> ScaleMode {
    OUTPUT.lock().unwrap().mode
}

/// How many output pixels a stage unit takes (1 in exact mode, where the
/// stage is drawn at its own size and then enlarged).
pub fn output_scale() -> f64 {
    let o = OUTPUT.lock().unwrap();
    if o.mode == ScaleMode::Exact {
        1.0
    } else {
        o.scale
    }
}

/// Resolution multiplier S for BitmapData copies the game draws vectors
/// into: the output scale (or the largest it can reach), at most 4; 1 (no copies) in exact mode or when
/// GCCS_BACKING_SCALE=1. GCCS_BACKING_SCALE=k forces k.
pub fn backing_scale() -> f64 {
    static FORCED: std::sync::OnceLock<Option<f64>> = std::sync::OnceLock::new();
    let o = OUTPUT.lock().unwrap();
    if o.mode == ScaleMode::Exact {
        return 1.0;
    }
    let s = FORCED.get_or_init(|| std::env::var("GCCS_BACKING_SCALE").ok().and_then(|v| v.parse().ok())).unwrap_or(o.scale.max(o.largest));
    // below about 1.1x a copy would cost memory for no visible gain
    if s < 1.1 {
        1.0
    } else {
        s.min(4.0)
    }
}

/// Draw a frame for an out_w x out_h output: the stage fitted inside it
/// keeping its aspect ratio, centred, with black bars where it does not
/// fill the output.
pub fn render_frame(out_w: i32, out_h: i32) -> Vec<u32> {
    render_frame_with(out_w, out_h, render_threads())
}

/// Where the stage goes in an out_w x out_h output: (x, y, width, height).
pub fn frame_layout(out_w: i32, out_h: i32) -> (i32, i32, i32, i32) {
    let l = lib();
    let (sw, sh) = (l.stage_w, l.stage_h);
    let fit = (out_w as f64 / sw).min(out_h as f64 / sh);
    let (mut fw, mut fh) = (((sw * fit).round() as i32).clamp(1, out_w.max(1)), ((sh * fit).round() as i32).clamp(1, out_h.max(1)));
    // within a pixel of the output's shape: fill it exactly
    if out_w - fw <= 1 && out_h - fh <= 1 {
        (fw, fh) = (out_w, out_h);
    }
    ((out_w - fw) / 2, (out_h - fh) / 2, fw, fh)
}

pub fn render_frame_with(out_w: i32, out_h: i32, threads: usize) -> Vec<u32> {
    let l = lib();
    let (sw, sh) = (l.stage_w, l.stage_h);
    let (ox, oy, fw, fh) = frame_layout(out_w, out_h);
    let frame = match scale_mode() {
        ScaleMode::Native => render_stage_with((fw as f64 / sw, fh as f64 / sh), fw, fh, threads),
        ScaleMode::Exact => {
            let (lw, lh) = (sw.round() as i32, sh.round() as i32);
            let one = render_stage_with((1.0, 1.0), lw, lh, threads);
            scale_nearest(&one, lw, lh, fw, fh)
        }
    };
    if (fw, fh) == (out_w, out_h) {
        return frame;
    }
    let mut out = vec![0xFF00_0000u32; (out_w * out_h) as usize];
    for y in 0..fh {
        let d = ((y + oy) * out_w + ox) as usize;
        out[d..d + fw as usize].copy_from_slice(&frame[(y * fw) as usize..][..fw as usize]);
    }
    out
}

/// Enlarge (or shrink) a w x h image to dw x dh, nearest pixel.
pub fn scale_nearest(src: &[u32], w: i32, h: i32, dw: i32, dh: i32) -> Vec<u32> {
    if (w, h) == (dw, dh) {
        return src.to_vec();
    }
    let xs: Vec<usize> = (0..dw).map(|x| ((x as i64 * w as i64) / dw as i64) as usize).collect();
    let mut out = Vec::with_capacity((dw * dh) as usize);
    for y in 0..dh {
        let row = &src[((y as i64 * h as i64 / dh as i64) as usize) * w as usize..][..w as usize];
        out.extend(xs.iter().map(|&x| row[x]));
    }
    out
}

/// Drawings into bitmaps covering at least this many pixels are split
/// among the render threads.
const BIG_DRAW: i64 = 1 << 14;

/// Threads for BitmapData.draw into large bitmaps (GCCS_DRAW_THREADS, else
/// the render threads).
fn draw_threads() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("GCCS_DRAW_THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or_else(render_threads).max(1))
}

/// BitmapData.draw: draw `source` (a display object or BitmapData) into
/// `dst` pixels. `scale` is the target's resolution multiplier (filter
/// sizes, hairlines); `hires` lets bitmaps be drawn from their
/// high-resolution copies (for display-only targets).
#[allow(clippy::too_many_arguments)]
pub fn draw_into(dst: &mut [u32], w: i32, h: i32, source: Val, matrix: &Mat, cx: &CxForm, mode: u8, clip: IRect, smoothing: bool, scale: f64, hires: bool) {
    let clip = clip.intersect(&IRect::wh(w, h));
    if clip.is_empty() {
        return;
    }
    let make = || {
        let mut r = Renderer::new(Mat::IDENTITY, scale);
        r.hires = hires;
        r
    };
    if let Some(b) = bmp_ptr(source) {
        let b = unsafe { &mut *b };
        if b.w == 0 || b.h == 0 {
            return;
        }
        b.data();
        let mut t = Target::new(dst, w, h);
        t.clip = clip;
        let Some((px, bw, bh, k)) = bitmap_pixels(&BmpRef::Data(source), hires) else { return };
        let m = matrix.mul(&Mat { a: 1.0 / k.0, d: 1.0 / k.1, ..Mat::IDENTITY });
        let m = if k != (1.0, 1.0) { snap(m, bw, bh) } else { m };
        let keep;
        let px = if px.as_ptr() == t.px.as_ptr() {
            keep = px.to_vec();
            &keep[..]
        } else {
            px
        };
        let bits = Bits { px, w: bw, h: bh };
        let c = Cx::from(cx);
        let mode = if mode == B_LAYER { B_NORMAL } else { mode };
        let int = |v: f64| (v - v.round()).abs() < 1e-6;
        if m.a == 1.0 && m.d == 1.0 && m.b == 0.0 && m.c == 0.0 && int(m.tx) && int(m.ty) {
            blit(&bits, m.tx.round() as i32, m.ty.round() as i32, &c, &mut t, mode);
            return;
        }
        let mut mipped = Vec::new();
        let (bits, inv) = paint::mip(bits, m.invert(), smoothing, &mut mipped);
        let paint = Paint::Bitmap { bits, inv, repeat: false, smooth: smoothing, lanczos: hires && use_lanczos(smoothing, &inv), cx: c };
        let (fw, fh) = (bw as f64, bh as f64);
        let b = m.transform_rect(&Rect { x0: 0.0, y0: 0.0, x1: fw, y1: fh });
        let area = IRect::cover(b.x0, b.y0, b.x1, b.y1).intersect(&clip);
        let big = !area.is_empty() && (area.w() as i64) * (area.h() as i64) >= BIG_DRAW;
        let threads = if big { draw_threads() } else { 1 };
        // (each pixel depends on the source and itself only)
        in_bands(t.px, w, (0, 0), clip, threads, &make, &|r, t| {
            r.path.clear();
            let a = tp(&m, 0.0, 0.0);
            r.path.move_to(a.0, a.1);
            for (x, y) in [(fw, 0.0), (fw, fh), (0.0, fh)] {
                let q = tp(&m, x, y);
                r.path.line_to(q.0, q.1);
            }
            r.path.close();
            r.fill_lines(false, Rule::NonZero, &paint, t, mode);
        });
        return;
    }
    let Some(o) = source.as_obj() else { return };
    if try_disp(source).is_none() {
        return;
    }
    let t0 = stats::start();
    prepare(o);
    stats::add(12, t0);
    let to_target = matrix.mul(&concat_matrix(o).invert());
    let make = || {
        let mut r = make();
        r.stage_to_target = to_target;
        r
    };
    let src = Shared(o);
    let b = reach_bounds(o, matrix, scale, false, 0);
    if mode <= B_LAYER {
        // large drawings are drawn in bands on the render pool; the object's
        // bounds decide (filters inside may reach a little further, which
        // only matters for this choice)
        let area = IRect::cover(b.x0, b.y0, b.x1, b.y1).intersect(&clip);
        let big = !area.is_empty() && (area.w() as i64) * (area.h() as i64) >= BIG_DRAW;
        let threads = if big { draw_threads() } else { 1 };
        let t0 = stats::start();
        in_bands(dst, w, (0, 0), clip, threads, &make, &|r, t| r.render_object(src.get(), matrix, cx, t, Mode::Root));
        stats::add(13, t0);
    } else {
        // a blend mode applies within the object's bounds (plus a pixel of
        // anti-aliasing), as in Flash
        let area = IRect::cover(b.x0 - 1.0, b.y0 - 1.0, b.x1 + 1.0, b.y1 + 1.0).intersect(&clip);
        if area.is_empty() {
            return;
        }
        let mut buf = vec![0u32; (area.w() * area.h()) as usize];
        let big = (area.w() as i64) * (area.h() as i64) >= BIG_DRAW;
        let threads = if big { draw_threads() } else { 1 };
        let t0 = stats::start();
        in_bands(&mut buf, area.w(), (area.x0, area.y0), area, threads, &make, &|r, t| r.render_object(src.get(), matrix, cx, t, Mode::Root));
        stats::add(13, t0);
        let mut t = Target::new(dst, w, h);
        t.clip = clip;
        composite(&buf, area, &Cx::IDENTITY, mode, &mut t);
    }
}

/// A BitmapData.draw made ready to run as a row operation (see work).
pub struct Drawing {
    steps: Vec<Step>,
    mode: u8,
    /// pixels it may touch; for a blend mode, the layer's
    area: IRect,
    /// pixels it works on, about
    pub cost: usize,
    scale: f64,
    hires: bool,
}

impl Drawing {
    /// Nothing would be drawn.
    pub fn is_empty(&self) -> bool {
        self.area.is_empty() || self.steps.is_empty()
    }

    /// Draw the target's rows `to`. `from`: the planes of the bitmaps read,
    /// as `gather` gave them.
    pub fn run(&self, to: &mut work::Band, from: &[work::Source]) {
        let (w, b0, b1) = (to.w, to.y0, to.y1);
        let band = IRect { x0: self.area.x0, x1: self.area.x1, y0: self.area.y0.max(b0), y1: self.area.y1.min(b1) };
        if band.is_empty() {
            return;
        }
        thread_local!(static R: std::cell::RefCell<Option<Renderer>> = const { std::cell::RefCell::new(None) });
        R.with_borrow_mut(|r| {
            let r = r.get_or_insert_with(|| Renderer::new(Mat::IDENTITY, 1.0));
            r.scale = self.scale;
            r.hires = self.hires;
            if self.mode <= B_LAYER {
                let mut t = Target { px: &mut *to.px, w, ox: 0, oy: b0, clip: band };
                draw_steps(&self.steps, r, &mut t, from);
                return;
            }
            let mut buf = work::scratch(band.w() as usize * band.h() as usize);
            let mut t = Target { px: &mut buf, w: band.w(), ox: band.x0, oy: band.y0, clip: band };
            draw_steps(&self.steps, r, &mut t, from);
            let mut t = Target { px: &mut *to.px, w, ox: 0, oy: b0, clip: band };
            composite(&buf, band, &Cx::IDENTITY, self.mode, &mut t);
        });
    }
}

/// Gathers a fingerprint of a drawing (work::Mark).
struct Prints(u64);

impl Prints {
    fn u(&mut self, v: u64) {
        self.0 = work::mix(self.0, v);
    }
    fn f(&mut self, v: f64) {
        self.u(v.to_bits());
    }
    fn mat(&mut self, m: &Mat) {
        [m.a, m.b, m.c, m.d, m.tx, m.ty].into_iter().for_each(|v| self.f(v));
    }
    fn cx(&mut self, c: &Cx) {
        c.mul.iter().chain(&c.add).for_each(|&v| self.u(v as u32 as u64));
    }
    fn rect(&mut self, r: &IRect) {
        self.u((r.x0 as u32 as u64) << 32 | r.y0 as u32 as u64);
        self.u((r.x1 as u32 as u64) << 32 | r.y1 as u32 as u64);
    }

    /// False if a step cannot be told from others.
    fn steps(&mut self, steps: &[Step]) -> bool {
        self.u(steps.len() as u64);
        steps.iter().all(|s| {
            match s {
                Step::Geom { g, m, cx, color, clip } => {
                    self.u(1);
                    self.u(g.serial);
                    self.mat(m);
                    self.cx(cx);
                    self.u(color.map_or(1 << 40, |c| c as u64));
                    self.rect(clip);
                    return g.serial != 0;
                }
                Step::Rect { r, hole, color, m, cx, clip } => {
                    self.u(2 + hole.is_some() as u64);
                    for r in std::iter::once(r).chain(hole) {
                        [r.0, r.1, r.2, r.3].into_iter().for_each(|v| self.f(v));
                    }
                    self.u(*color as u64);
                    self.mat(m);
                    self.cx(cx);
                    self.rect(clip);
                }
                Step::Bits { src, m, smooth, cx, mode, clip } => {
                    self.u(4);
                    self.u((*src as u64) << 9 | (*smooth as u64) << 8 | *mode as u64);
                    self.mat(m);
                    self.cx(cx);
                    self.rect(clip);
                }
                Step::Layer(l) => {
                    self.u(5 + l.mask.is_some() as u64);
                    if !self.steps(&l.steps) || !l.mask.as_ref().is_none_or(|m| self.steps(m)) {
                        return false;
                    }
                    self.rect(&l.area);
                    for v in [l.margins.0, l.margins.1, l.margins.2, l.margins.3, l.mode as i32, l.filters.len() as i32] {
                        self.u(v as u32 as u64);
                    }
                    self.cx(&l.cx);
                    self.rect(&l.clip);
                    l.filters.iter().for_each(|f| self.u(f.print()));
                }
            }
            true
        })
    }
}

impl Drawing {
    /// What it does, for work::rows (without what it reads); None: it
    /// cannot be said. `sizes`: of the planes it reads.
    pub fn mark(&self, sizes: &[(u32, u32)]) -> Option<work::Mark> {
        let mut p = Prints(6);
        p.u((self.mode as u64) << 2 | (self.hires as u64) << 1 | lanczos::enabled() as u64);
        p.f(self.scale);
        p.rect(&self.area);
        if !p.steps(&self.steps) {
            return None;
        }
        // the rows it can touch
        let near = |m: &Mat, (x, y, w, h): (f64, f64, f64, f64)| {
            let b = m.transform_rect(&Rect::xywh(x, y, w, h));
            (IRect::cover(b.x0 - 2.0, b.y0 - 2.0, b.x1 + 2.0, b.y1 + 2.0), b.x0.is_finite() && b.y0.is_finite() && b.x1.is_finite() && b.y1.is_finite())
        };
        let (mut y0, mut y1) = (i32::MAX, i32::MIN);
        if self.mode > B_LAYER {
            // the layer is blended in all of the area
            (y0, y1) = (self.area.y0, self.area.y1);
        }
        for s in &self.steps {
            let (r, clip) = match s {
                // (as draw_geom skips it)
                Step::Geom { g, m, clip, .. } => {
                    let b = m.transform_rect(&g.bounds);
                    let pad = g.fixed_pad * self.scale + 2.0;
                    (IRect::cover(b.x0 - pad, b.y0 - pad, b.x1 + pad, b.y1 + pad), clip)
                }
                Step::Layer(l) => (l.area, &l.clip),
                Step::Rect { r, m, clip, .. } => {
                    let (b, known) = near(m, *r);
                    (if known && r.2 >= 0.0 && r.3 >= 0.0 { b } else { *clip }, clip)
                }
                Step::Bits { src, m, clip, .. } => {
                    let (w, h) = sizes[*src];
                    let (b, known) = near(m, (0.0, 0.0, w as f64, h as f64));
                    (if known { b } else { *clip }, clip)
                }
            };
            let r = r.intersect(clip).intersect(&self.area);
            if !r.is_empty() {
                (y0, y1) = (y0.min(r.y0), y1.max(r.y1));
            }
        }
        Some(work::Mark { id: p.0, y0: y0.min(y1), y1 })
    }
}

/// Draw what a renderer gathered (see Collect) into `t`.
fn draw_steps(steps: &[Step], r: &mut Renderer, t: &mut Target, from: &[work::Source]) {
    let all = t.clip;
    for s in steps {
        let clip = match s {
            Step::Geom { clip, .. } | Step::Rect { clip, .. } | Step::Bits { clip, .. } => clip,
            Step::Layer(l) => &l.clip,
        };
        t.clip = all.intersect(clip);
        if t.clip.is_empty() {
            continue;
        }
        match s {
            Step::Geom { g, m, cx, color, .. } => r.draw_geom(g, m, cx, *color, t, B_NORMAL),
            Step::Rect { r: q, hole, color, m, cx, .. } => r.fill_rect(*q, *hole, *color, m, cx, t),
            Step::Bits { src, m, smooth, cx, mode, .. } => r.draw_bits(&Bits { px: from[*src].px, w: from[*src].w as u32, h: from[*src].h as u32 }, m, *smooth, cx, *mode, t),
            Step::Layer(l) => l.draw(r, t, from),
        }
    }
    t.clip = all;
}

impl LayerStep {
    /// As render_layered and render_clipped do it.
    fn draw(&self, rd: &mut Renderer, t: &mut Target, from: &[work::Source]) {
        let r = layer_part(&self.area, self.margins, &t.clip);
        if no_layer(&r) {
            return;
        }
        let (w, h, origin) = (r.w() as usize, r.h() as usize, (self.area.x0, self.area.y0));
        let mut buf = work::scratch(w * h);
        draw_steps(&self.steps, rd, &mut Target::part(&mut buf, r, origin), from);
        fcache::apply(&self.filters, &mut buf, w, h);
        if let Some(mask) = &self.mask {
            let mut mbuf = work::scratch(w * h);
            let was = std::mem::replace(&mut rd.mask_mode, true);
            draw_steps(mask, rd, &mut Target::part(&mut mbuf, r, origin), from);
            rd.mask_mode = was;
            apply_mask(&mut buf, &mbuf);
        }
        composite(&buf, r, &self.cx, self.mode, t);
    }
}

impl Renderer {
    /// Whether an unsmoothed bitmap sampled through `inv` (device to source)
    /// is drawn with the Lanczos filter: only enlarged, at a high
    /// resolution (at 1:1 Flash's own pixels are kept).
    fn lanczos(&self, smooth: bool, inv: &Mat) -> bool {
        self.hires && use_lanczos(smooth, inv)
    }

    /// Whether bitmaps are drawn from their high-resolution copies.
    fn copies(&self) -> bool {
        self.hires && !(self.output && shrink::plain(self.scale))
    }

    /// Whether a bitmap (`k` pixels per logical one) sampled through `inv`
    /// is averaged.
    fn shrinks(&self, k: (f64, f64), inv: &Mat) -> bool {
        self.output && shrink::wanted(k, self.scale) && shrink::shrinks(inv)
    }

    /// Draw a bitmap's pixels placed by `m`, as draw_into and draw_bitmap do.
    fn draw_bits(&mut self, bits: &Bits, m: &Mat, smooth: bool, cx: &Cx, mode: u8, t: &mut Target) {
        let int = |v: f64| (v - v.round()).abs() < 1e-6;
        if m.a == 1.0 && m.d == 1.0 && m.b == 0.0 && m.c == 0.0 && int(m.tx) && int(m.ty) {
            blit(bits, m.tx.round() as i32, m.ty.round() as i32, cx, t, mode);
            return;
        }
        let (fw, fh) = (bits.w as f64, bits.h as f64);
        let mut mipped = Vec::new();
        let (bits, inv) = paint::mip(Bits { px: bits.px, w: bits.w, h: bits.h }, m.invert(), smooth, &mut mipped);
        let paint = Paint::Bitmap { bits, inv, repeat: false, smooth, lanczos: self.lanczos(smooth, &inv), cx: *cx };
        self.path.clear();
        let a = tp(m, 0.0, 0.0);
        self.path.move_to(a.0, a.1);
        for (x, y) in [(fw, 0.0), (fw, fh), (0.0, fh)] {
            let q = tp(m, x, y);
            self.path.line_to(q.0, q.1);
        }
        self.path.close();
        self.fill_lines(false, Rule::NonZero, &paint, t, mode);
    }
}

/// What `draw_into` would draw, gathered to be drawn later. None when it
/// can only be drawn at once. `dst`: the bitmap drawn into. Also the bitmaps
/// it reads, each once (their copies if `hires` and they have one).
#[allow(clippy::too_many_arguments)]
pub fn gather(dst: *mut crate::flash::bitmapdata::BmpData, (w, h): (i32, i32), source: Val, matrix: &Mat, cx: &CxForm, mode: u8, clip: IRect, smoothing: bool, scale: f64, hires: bool) -> Option<(Drawing, Vec<*mut crate::flash::bitmapdata::BmpData>)> {
    let clip = clip.intersect(&IRect::wh(w, h));
    let mut d = Drawing { steps: Vec::new(), mode, area: clip, cost: 0, scale, hires };
    if clip.is_empty() {
        return Some((d, Vec::new()));
    }
    if let Some(b) = bmp_ptr(source) {
        if b == dst {
            return None;
        }
        let b_ = unsafe { &mut *b };
        if b_.w == 0 || b_.h == 0 {
            return Some((d, Vec::new()));
        }
        b_.decode();
        let ((pw, ph), m) = match (&b_.hi, hires) {
            (Some(hi), true) => ((hi.w, hi.h), snap(matrix.mul(&Mat { a: 1.0 / hi.sx, d: 1.0 / hi.sy, ..Mat::IDENTITY }), hi.w, hi.h)),
            _ => ((b_.w, b_.h), *matrix),
        };
        let r = m.transform_rect(&Rect { x0: 0.0, y0: 0.0, x1: pw as f64, y1: ph as f64 });
        d.area = IRect::cover(r.x0 - 1.0, r.y0 - 1.0, r.x1 + 1.0, r.y1 + 1.0).intersect(&clip);
        d.cost = d.area.w().max(0) as usize * d.area.h().max(0) as usize;
        // the pixels are blended as they are drawn, without a layer
        d.mode = B_NORMAL;
        let mode = if mode == B_LAYER { B_NORMAL } else { mode };
        d.steps.push(Step::Bits { src: 0, m, smooth: smoothing, cx: Cx::from(cx), mode, clip });
        return Some((d, vec![b]));
    }
    let Some(o) = source.as_obj() else { return Some((d, Vec::new())) };
    if try_disp(source).is_none() {
        return Some((d, Vec::new()));
    }
    prepare_(o, false);
    let b = reach_bounds(o, matrix, scale, false, 0);
    if mode > B_LAYER {
        d.area = IRect::cover(b.x0 - 1.0, b.y0 - 1.0, b.x1 + 1.0, b.y1 + 1.0).intersect(&clip);
        if d.area.is_empty() {
            return Some((d, Vec::new()));
        }
    }
    let mut r = Renderer::new(matrix.mul(&concat_matrix(o).invert()), scale);
    r.hires = hires;
    r.collect = Some(Collect::default());
    let mut t = Target { px: &mut [], w, ox: 0, oy: 0, clip: d.area };
    r.render_object(o, matrix, cx, &mut t, Mode::Root);
    let c = r.collect.take().unwrap();
    if c.failed || c.reads.contains(&dst) {
        return None;
    }
    let r = IRect::cover(b.x0, b.y0, b.x1, b.y1).intersect(&clip);
    d.cost = r.w().max(0) as usize * r.h().max(0) as usize;
    d.steps = c.steps;
    Some((d, c.reads))
}
